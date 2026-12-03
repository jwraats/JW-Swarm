using System.Diagnostics;
using System.Text;
using System.Text.Json;
using LLama;
using LLama.Common;
using LLama.Sampling;
using LLama.Transformers;
using JwSwarmNode.Core.Proto;

namespace JwSwarmNode.Core.Backend;

/// <summary>Cumulative token accounting for a single model.</summary>
public sealed class ModelTokenUsage
{
    public ulong InputTokens { get; set; }
    public ulong OutputTokens { get; set; }
    public ulong Requests { get; set; }
}

/// <summary>Rolling throughput statistics across all completions.</summary>
public readonly record struct BackendStats(double AvgTps, double LastTps);

/// <summary>Owner-controlled limits applied by the backend.</summary>
/// <param name="MemoryLimitMb">Resident model budget (VRAM when layers are offloaded).</param>
/// <param name="GpuLayers">Layers to offload; null offloads all, 0 is CPU only.</param>
/// <param name="GpuPowerPct">Best-effort GPU duty cycle, 1..100.</param>
/// <param name="MaxContext">Upper bound on the context window (tokens).</param>
public readonly record struct BackendSettings(ulong MemoryLimitMb, int? GpuLayers, byte GpuPowerPct, uint MaxContext);

/// <summary>
/// Real llama.cpp inference backend built on LLamaSharp. Mirrors the macOS
/// <c>LlamaBackend</c>: multiple models stay resident in memory LRU-style
/// within the configured memory budget (artifact file size used as the
/// resident size), prompts run one at a time with the model's chat template
/// and the request's sampling settings, and per-model token usage plus
/// throughput stats are tracked. Layers are offloaded to the GPU through the
/// Vulkan (or CUDA) backend when one is available.
/// </summary>
public sealed class BackendManager : IDisposable
{
    private sealed class ResidentModel
    {
        public required LLamaWeights Weights { get; init; }
        public required ModelParams Parameters { get; init; }
        public required ulong ResidentSizeMb { get; init; }
    }

    private readonly object _lock = new();
    private readonly record struct ReadyModel(string Dir, uint ContextLength);

    private readonly Dictionary<string, ReadyModel> _ready = new();      // id -> artifact
    private readonly Dictionary<string, ResidentModel> _loaded = new();  // id -> resident model
    private readonly List<string> _loadedOrder = new();                  // LRU order, oldest first
    private readonly Dictionary<string, ModelTokenUsage> _tokenUsage = new();
    private readonly SemaphoreSlim _inference = new(1, 1);
    private readonly ulong _memoryLimitMb;
    private readonly BackendSettings _settings;
    private int _inFlight;

    private ulong _totalCompletionTokens;
    private double _totalGenerationSeconds;
    private double _lastTps;

    public BackendManager(BackendSettings settings)
    {
        _memoryLimitMb = settings.MemoryLimitMb == 0 ? 24000 : settings.MemoryLimitMb;
        _settings = settings with
        {
            GpuPowerPct = Math.Clamp(settings.GpuPowerPct, (byte)1, (byte)100),
            MaxContext = settings.MaxContext == 0 ? 8192 : settings.MaxContext,
        };
    }

    /// <summary>Requests queued or running right now.</summary>
    public int InFlight => Volatile.Read(ref _inFlight);

    /// <summary>Most recently used resident model id, if any.</summary>
    public string? LoadedModel
    {
        get { lock (_lock) { return _loadedOrder.Count > 0 ? _loadedOrder[^1] : null; } }
    }

    /// <summary>Models currently resident in memory (LRU order, oldest first).</summary>
    public List<string> LoadedModels()
    {
        lock (_lock) { return new List<string>(_loadedOrder); }
    }

    /// <summary>Rolling throughput statistics.</summary>
    public BackendStats Stats()
    {
        lock (_lock)
        {
            var avg = _totalGenerationSeconds > 0
                ? _totalCompletionTokens / _totalGenerationSeconds
                : 0.0;
            return new BackendStats(avg, _lastTps);
        }
    }

    /// <summary>Per-model cumulative token usage.</summary>
    public Dictionary<string, ModelTokenUsage> TokenUsage()
    {
        lock (_lock)
        {
            return _tokenUsage.ToDictionary(
                kv => kv.Key,
                kv => new ModelTokenUsage
                {
                    InputTokens = kv.Value.InputTokens,
                    OutputTokens = kv.Value.OutputTokens,
                    Requests = kv.Value.Requests,
                });
        }
    }

    /// <summary>
    /// Registers a downloaded model if its artifact fits the memory budget.
    /// Oversized or missing artifacts are skipped so they are never reported
    /// as ready, mirroring the macOS backend behavior.
    /// </summary>
    public void Register(string id, string dir, uint contextLength)
    {
        var file = ModelFile(dir);
        var sizeMb = file is null ? null : FileSizeMb(file);
        lock (_lock)
        {
            if (file is null || sizeMb is null || sizeMb.Value > _memoryLimitMb)
            {
                _ready.Remove(id);
                return;
            }
            _ready[id] = new ReadyModel(dir, contextLength == 0 ? 4096 : contextLength);
        }
    }

    /// <summary>Sorted list of ready (registered, fitting) model ids.</summary>
    public List<string> Ready()
    {
        lock (_lock)
        {
            var ids = _ready.Keys.ToList();
            ids.Sort(StringComparer.Ordinal);
            return ids;
        }
    }

    /// <summary>
    /// Dispatches a prompt. Rejects unregistered models immediately, then runs
    /// generation in the background (one inference at a time) streaming
    /// TokenChunk/Done/Error frames via <paramref name="send"/>.
    /// </summary>
    public void Dispatch(PromptDispatch pd, Action<string> send)
    {
        ReadyModel ready;
        bool found;
        lock (_lock) { found = _ready.TryGetValue(pd.Model, out ready); }
        if (!found)
        {
            send(MessageCodec.Encode(MessageType.Error, new ProtoError
            {
                RequestId = pd.RequestId,
                Message = $"Model file missing for {pd.Model}",
            }));
            return;
        }

        Interlocked.Increment(ref _inFlight);
        _ = Task.Run(async () =>
        {
            await _inference.WaitAsync();
            try
            {
                await GenerateAsync(pd, ready, send);
            }
            catch (Exception ex)
            {
                send(MessageCodec.Encode(MessageType.Error, new ProtoError
                {
                    RequestId = pd.RequestId,
                    Message = $"inference failed: {ex.Message}",
                }));
            }
            finally
            {
                _inference.Release();
                Interlocked.Decrement(ref _inFlight);
            }
        });
    }

    private async Task GenerateAsync(PromptDispatch pd, ReadyModel ready, Action<string> send)
    {
        var contextSize = Math.Max(256u, Math.Min(ready.ContextLength, _settings.MaxContext));
        var loaded = EnsureLoaded(pd.Model, ready.Dir, contextSize);
        var request = GenerationRequest.FromPayload(pd.Payload);
        var prompt = RenderPrompt(loaded.Weights, request);

        uint promptTokens;
        try
        {
            promptTokens = (uint)loaded.Weights
                .Tokenize(prompt, true, true, Encoding.UTF8).Length;
        }
        catch (Exception)
        {
            promptTokens = (uint)(prompt.Length / 4);
        }
        if (promptTokens >= contextSize)
        {
            throw new InvalidOperationException(
                $"prompt is {promptTokens} tokens, which does not fit the {contextSize}-token context");
        }
        var room = (int)(contextSize - promptTokens);
        var maxTokens = Math.Min(request.MaxTokens ?? room, room);

        var executor = new StatelessExecutor(loaded.Weights, loaded.Parameters);
        var inferenceParams = new InferenceParams
        {
            MaxTokens = maxTokens,
            SamplingPipeline = request.Temperature <= 0
                ? new GreedySamplingPipeline()
                : new DefaultSamplingPipeline
                {
                    Temperature = request.Temperature,
                    TopP = request.TopP,
                    TopK = 40,
                    Seed = request.Seed ?? (uint)Random.Shared.Next(),
                },
        };

        var stop = new StopFilter(request.Stop);
        uint index = 0;
        uint completionTokens = 0;
        void Emit(string text)
        {
            if (text.Length == 0) return;
            send(MessageCodec.Encode(MessageType.TokenChunk, new TokenChunk
            {
                RequestId = pd.RequestId,
                Delta = text,
                Index = index++,
            }));
        }

        var sw = Stopwatch.StartNew();
        var step = Stopwatch.StartNew();
        await foreach (var piece in executor.InferAsync(prompt, inferenceParams))
        {
            completionTokens++;
            Emit(stop.Push(piece));
            if (stop.Stopped) break;
            var delay = ThrottleDelay(_settings.GpuPowerPct, step.Elapsed);
            if (delay > TimeSpan.Zero) await Task.Delay(delay);
            step.Restart();
        }
        Emit(stop.Finish());
        sw.Stop();

        // The executor ends on end-of-generation or on MaxTokens; only the
        // latter (without a stop sequence) is a "length" finish.
        var finishReason = !stop.Stopped && completionTokens >= maxTokens ? "length" : "stop";

        lock (_lock)
        {
            var seconds = sw.Elapsed.TotalSeconds;
            _totalCompletionTokens += completionTokens;
            _totalGenerationSeconds += seconds;
            _lastTps = seconds > 0 ? completionTokens / seconds : 0;
            if (!_tokenUsage.TryGetValue(pd.Model, out var usage))
            {
                usage = new ModelTokenUsage();
                _tokenUsage[pd.Model] = usage;
            }
            usage.InputTokens += promptTokens;
            usage.OutputTokens += completionTokens;
            usage.Requests += 1;
        }

        send(MessageCodec.Encode(MessageType.Done, new Done
        {
            RequestId = pd.RequestId,
            Usage = new Usage
            {
                PromptTokens = promptTokens,
                CompletionTokens = completionTokens,
                TotalTokens = promptTokens + completionTokens,
            },
            FinishReason = finishReason,
        }));
    }

    /// <summary>
    /// Renders the conversation with the model's own chat template, falling
    /// back to a plain transcript when the model has none.
    /// </summary>
    private static string RenderPrompt(LLamaWeights weights, GenerationRequest request)
    {
        if (request.Messages.Count == 0) return request.FallbackPrompt();
        try
        {
            var template = new LLamaTemplate(weights) { AddAssistant = true };
            foreach (var m in request.Messages) template.Add(m.Role, m.Content);
            return PromptTemplateTransformer.ToModelPrompt(template);
        }
        catch (Exception)
        {
            return request.FallbackPrompt();
        }
    }

    /// <summary>
    /// Best-effort GPU power limit: idle after each token so the device is busy
    /// only <paramref name="pct"/>% of the time. 100 disables throttling.
    /// </summary>
    internal static TimeSpan ThrottleDelay(byte pct, TimeSpan busy)
    {
        var p = Math.Clamp((int)pct, 1, 100);
        return p >= 100 ? TimeSpan.Zero : busy * (100 - p) / p;
    }

    /// <summary>
    /// Ensures the model is resident, evicting least-recently-used models as
    /// needed to stay within the memory budget (the requested model is never
    /// evicted to make room for itself).
    /// </summary>
    private ResidentModel EnsureLoaded(string id, string dir, uint contextSize)
    {
        lock (_lock)
        {
            if (_loaded.TryGetValue(id, out var existing))
            {
                _loadedOrder.Remove(id);
                _loadedOrder.Add(id);
                return existing;
            }
        }

        var file = ModelFile(dir)
            ?? throw new FileNotFoundException($"no model artifact in {dir}");
        var sizeMb = FileSizeMb(file) ?? 1;

        lock (_lock)
        {
            TrimLoadedToBudget(preferred: id, reservingMb: sizeMb);
        }

        var parameters = new ModelParams(file)
        {
            ContextSize = contextSize,
            // Offload every layer unless the owner set a limit; llama.cpp
            // keeps them on the CPU when no GPU backend/device is available.
            GpuLayerCount = _settings.GpuLayers ?? 999,
            BatchSize = 512,
        };
        var weights = LLamaWeights.LoadFromFile(parameters);
        var loaded = new ResidentModel
        {
            Weights = weights,
            Parameters = parameters,
            ResidentSizeMb = sizeMb,
        };

        lock (_lock)
        {
            _loaded[id] = loaded;
            _loadedOrder.Remove(id);
            _loadedOrder.Add(id);
        }
        return loaded;
    }

    /// <summary>Evicts LRU models until resident size + reservation fits the budget. Caller holds the lock.</summary>
    private void TrimLoadedToBudget(string preferred, ulong reservingMb)
    {
        while (_loadedOrder.Count > 0)
        {
            var resident = _loaded.Values.Aggregate(0UL, (a, m) => a + m.ResidentSizeMb);
            if (resident + reservingMb <= _memoryLimitMb) return;

            var victim = _loadedOrder.FirstOrDefault(m => m != preferred);
            if (victim is null) return;
            _loadedOrder.Remove(victim);
            if (_loaded.Remove(victim, out var evicted))
            {
                evicted.Weights.Dispose();
            }
        }
    }

    /// <summary>Resolves a model artifact: prefer *.gguf, then weights.bin, then any non-marker file.</summary>
    internal static string? ModelFile(string dir)
    {
        try
        {
            var gguf = Directory.EnumerateFiles(dir, "*.gguf").OrderBy(p => p).FirstOrDefault();
            if (gguf is not null) return gguf;

            var weights = Path.Combine(dir, "weights.bin");
            if (File.Exists(weights)) return weights;

            return Directory.EnumerateFiles(dir)
                .Where(p => !Path.GetFileName(p).Equals("sha256", StringComparison.OrdinalIgnoreCase)
                            && !p.EndsWith(".partial", StringComparison.OrdinalIgnoreCase))
                .OrderBy(p => p)
                .FirstOrDefault();
        }
        catch (Exception)
        {
            return null;
        }
    }

    private static ulong? FileSizeMb(string path)
    {
        try
        {
            var len = new FileInfo(path).Length;
            return Math.Max(1UL, (ulong)((len + (1024 * 1024) - 1) / (1024 * 1024)));
        }
        catch (Exception)
        {
            return null;
        }
    }

    public void Dispose()
    {
        lock (_lock)
        {
            foreach (var m in _loaded.Values) m.Weights.Dispose();
            _loaded.Clear();
            _loadedOrder.Clear();
        }
        _inference.Dispose();
    }
}
