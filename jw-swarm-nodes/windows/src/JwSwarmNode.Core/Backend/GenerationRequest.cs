using System.Text;
using System.Text.Json;

namespace JwSwarmNode.Core.Backend;

/// <summary>One chat message with its content flattened to text.</summary>
public readonly record struct ChatMessage(string Role, string Content);

/// <summary>
/// Generation settings parsed from an OpenAI chat-completion payload. Mirrors
/// the Linux node's <c>request.rs</c>.
/// </summary>
public sealed class GenerationRequest
{
    public List<ChatMessage> Messages { get; } = new();
    public string? RawPrompt { get; private set; }
    public int? MaxTokens { get; private set; }
    public float Temperature { get; private set; } = 1.0f;
    public float TopP { get; private set; } = 1.0f;
    public uint? Seed { get; private set; }
    public List<string> Stop { get; } = new();

    public static GenerationRequest FromPayload(JsonElement payload)
    {
        var r = new GenerationRequest();
        if (payload.ValueKind != JsonValueKind.Object) return r;

        if (payload.TryGetProperty("messages", out var msgs) && msgs.ValueKind == JsonValueKind.Array)
        {
            foreach (var m in msgs.EnumerateArray())
            {
                if (m.ValueKind != JsonValueKind.Object) continue;
                if (!m.TryGetProperty("role", out var role) || role.ValueKind != JsonValueKind.String) continue;
                var content = m.TryGetProperty("content", out var c) ? FlattenContent(c) : "";
                r.Messages.Add(new ChatMessage(role.GetString() ?? "", content));
            }
        }

        if (payload.TryGetProperty("prompt", out var p) && p.ValueKind == JsonValueKind.String)
            r.RawPrompt = p.GetString();

        foreach (var key in new[] { "max_completion_tokens", "max_tokens" })
        {
            if (payload.TryGetProperty(key, out var mt) && mt.ValueKind == JsonValueKind.Number
                && mt.TryGetInt64(out var n))
            {
                r.MaxTokens = (int)Math.Clamp(n, 1, int.MaxValue);
                break;
            }
        }

        if (payload.TryGetProperty("temperature", out var t) && t.ValueKind == JsonValueKind.Number)
            r.Temperature = (float)Math.Clamp(t.GetDouble(), 0.0, 2.0);
        if (payload.TryGetProperty("top_p", out var tp) && tp.ValueKind == JsonValueKind.Number)
        {
            var v = (float)Math.Clamp(tp.GetDouble(), 0.0, 1.0);
            if (v > 0) r.TopP = v;
        }
        if (payload.TryGetProperty("seed", out var sd) && sd.ValueKind == JsonValueKind.Number
            && sd.TryGetInt64(out var seed))
            r.Seed = unchecked((uint)seed);

        if (payload.TryGetProperty("stop", out var stop))
        {
            if (stop.ValueKind == JsonValueKind.String && !string.IsNullOrEmpty(stop.GetString()))
                r.Stop.Add(stop.GetString()!);
            else if (stop.ValueKind == JsonValueKind.Array)
                r.Stop.AddRange(stop.EnumerateArray()
                    .Where(e => e.ValueKind == JsonValueKind.String && !string.IsNullOrEmpty(e.GetString()))
                    .Select(e => e.GetString()!)
                    .Take(4));
        }
        return r;
    }

    /// <summary>Plain-text transcript for models without a usable chat template.</summary>
    public string FallbackPrompt()
    {
        if (Messages.Count == 0) return RawPrompt ?? "";
        var sb = new StringBuilder();
        foreach (var m in Messages) sb.Append(m.Role).Append(": ").Append(m.Content).Append('\n');
        sb.Append("assistant: ");
        return sb.ToString();
    }

    private static string FlattenContent(JsonElement c) => c.ValueKind switch
    {
        JsonValueKind.String => c.GetString() ?? "",
        JsonValueKind.Array => string.Join("\n", c.EnumerateArray().Select(part =>
            part.ValueKind == JsonValueKind.String ? part.GetString()
            : part.ValueKind == JsonValueKind.Object && part.TryGetProperty("text", out var t)
              && t.ValueKind == JsonValueKind.String ? t.GetString()
            : null).Where(s => s is not null)),
        _ => "",
    };
}

/// <summary>
/// Streams text through while watching for stop sequences. Text that could be
/// the start of a stop sequence is held back until it is clear either way.
/// </summary>
public sealed class StopFilter
{
    private readonly List<string> _stops;
    private readonly StringBuilder _pending = new();

    public StopFilter(IEnumerable<string> stops) => _stops = stops.ToList();

    public bool Stopped { get; private set; }

    /// <summary>Adds generated text; returns the text that is safe to emit now.</summary>
    public string Push(string piece)
    {
        if (Stopped) return "";
        _pending.Append(piece);
        var text = _pending.ToString();
        if (_stops.Count == 0)
        {
            _pending.Clear();
            return text;
        }

        var hit = _stops.Select(s => text.IndexOf(s, StringComparison.Ordinal))
            .Where(i => i >= 0).DefaultIfEmpty(-1).Min();
        if (hit >= 0)
        {
            Stopped = true;
            _pending.Clear();
            return text[..hit];
        }

        var hold = _stops.Select(s => LongestSuffixPrefix(text, s)).DefaultIfEmpty(0).Max();
        var cut = text.Length - hold;
        _pending.Clear().Append(text[cut..]);
        return text[..cut];
    }

    /// <summary>Flushes held-back text at the end of generation.</summary>
    public string Finish()
    {
        if (Stopped) return "";
        var rest = _pending.ToString();
        _pending.Clear();
        return rest;
    }

    private static int LongestSuffixPrefix(string text, string stop)
    {
        for (var n = Math.Min(stop.Length - 1, text.Length); n > 0; n--)
        {
            if (string.CompareOrdinal(text, text.Length - n, stop, 0, n) == 0) return n;
        }
        return 0;
    }
}
