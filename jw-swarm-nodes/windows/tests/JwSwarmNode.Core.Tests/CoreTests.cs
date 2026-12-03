using System.Text.Json;
using JwSwarmNode.Core.Backend;
using JwSwarmNode.Core.Config;
using JwSwarmNode.Core.Gpu;
using JwSwarmNode.Core.Proto;
using Xunit;

namespace JwSwarmNode.Core.Tests;

public class GenerationRequestTests
{
    private static GenerationRequest Parse(string json)
        => GenerationRequest.FromPayload(JsonDocument.Parse(json).RootElement);

    [Fact]
    public void ParsesMessagesAndDefaults()
    {
        var r = Parse("""
            {"messages":[{"role":"system","content":"be brief"},
                         {"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]},
                         {"role":"assistant","content":null}]}
            """);
        Assert.Equal(3, r.Messages.Count);
        Assert.Equal("a\nb", r.Messages[1].Content);
        Assert.Equal("", r.Messages[2].Content);
        Assert.Null(r.MaxTokens);
        Assert.Equal(1.0f, r.Temperature);
        Assert.Equal(1.0f, r.TopP);
        Assert.Empty(r.Stop);
    }

    [Fact]
    public void ParsesSamplingAndLimits()
    {
        var r = Parse("""
            {"max_tokens":50,"max_completion_tokens":20,"temperature":9,"top_p":0.9,"seed":7,"stop":["\n\n","","END"]}
            """);
        Assert.Equal(20, r.MaxTokens);
        Assert.Equal(2.0f, r.Temperature);
        Assert.Equal(0.9f, r.TopP, 3);
        Assert.Equal(7u, r.Seed);
        Assert.Equal(new[] { "\n\n", "END" }, r.Stop);
        Assert.Equal(new[] { "x" }, Parse("""{"stop":"x"}""").Stop);
    }

    [Fact]
    public void FallbackPromptIsATranscript()
    {
        Assert.Equal("user: hi\nassistant: ", Parse("""{"messages":[{"role":"user","content":"hi"}]}""").FallbackPrompt());
        Assert.Equal("raw", Parse("""{"prompt":"raw"}""").FallbackPrompt());
    }
}

public class StopFilterTests
{
    [Fact]
    public void PassesThroughWithoutStops()
    {
        var f = new StopFilter(Array.Empty<string>());
        Assert.Equal("ab", f.Push("ab"));
        Assert.Equal("", f.Finish());
    }

    [Fact]
    public void CutsAtStopAcrossPieces()
    {
        var f = new StopFilter(new[] { "END" });
        Assert.Equal("hello ", f.Push("hello E"));
        Assert.Equal("", f.Push("N"));
        Assert.Equal("", f.Push("D more"));
        Assert.True(f.Stopped);
        Assert.Equal("", f.Finish());
    }

    [Fact]
    public void ReleasesFalseAlarm()
    {
        var f = new StopFilter(new[] { "END" });
        Assert.Equal("", f.Push("E"));
        Assert.Equal("Ex", f.Push("x"));
        Assert.Equal("", f.Push("EN"));
        Assert.Equal("EN", f.Finish());
    }
}

public class SchedulingTests
{
    private static Schedule S(string from, string until) => new() { AwakeFrom = from, AwakeUntil = until };
    private static DateTime At(int h, int m) => new(2026, 1, 1, h, m, 0);

    [Fact]
    public void ParsesHhmm()
    {
        Assert.Equal(450, Scheduling.ParseHhmm(" 07:30 "));
        Assert.Null(Scheduling.ParseHhmm("24:00"));
        Assert.Null(Scheduling.ParseHhmm("noon"));
        Assert.Null(Scheduling.ParseHhmm(""));
    }

    [Fact]
    public void EmptyScheduleIsAlwaysAwake()
    {
        Assert.True(Scheduling.IsWithinWindow(S("", ""), At(3, 0)));
        Assert.True(Scheduling.IsWithinWindow(S("08:00", "08:00"), At(3, 0)));
    }

    [Fact]
    public void WindowWrappingMidnight()
    {
        var s = S("22:00", "07:00");
        Assert.True(Scheduling.IsWithinWindow(s, At(23, 0)));
        Assert.True(Scheduling.IsWithinWindow(s, At(6, 59)));
        Assert.False(Scheduling.IsWithinWindow(s, At(7, 0)));
        Assert.False(Scheduling.IsWithinWindow(s, At(12, 0)));
    }

    [Fact]
    public void DrainsBeforeSleeping()
    {
        Assert.Equal(ScheduleStateValue.Awake, Scheduling.Next(ScheduleStateValue.Asleep, true, 0));
        Assert.Equal(ScheduleStateValue.Draining, Scheduling.Next(ScheduleStateValue.Awake, false, 2));
        Assert.Equal(ScheduleStateValue.Draining, Scheduling.Next(ScheduleStateValue.Draining, false, 1));
        Assert.Equal(ScheduleStateValue.Asleep, Scheduling.Next(ScheduleStateValue.Draining, false, 0));
        Assert.Equal(ScheduleStateValue.Asleep, Scheduling.Next(ScheduleStateValue.Asleep, false, 3));
    }
}

public class BackendTests
{
    [Fact]
    public void ThrottleScalesIdleTime()
    {
        var busy = TimeSpan.FromMilliseconds(30);
        Assert.Equal(TimeSpan.Zero, BackendManager.ThrottleDelay(100, busy));
        Assert.Equal(TimeSpan.FromMilliseconds(30), BackendManager.ThrottleDelay(50, busy));
        Assert.Equal(TimeSpan.FromMilliseconds(90), BackendManager.ThrottleDelay(25, busy));
    }

    [Fact]
    public void ModelFilePrefersGguf()
    {
        var dir = Directory.CreateTempSubdirectory("jw-test-").FullName;
        try
        {
            File.WriteAllText(Path.Combine(dir, "sha256"), "x");
            Assert.Null(BackendManager.ModelFile(dir));
            File.WriteAllText(Path.Combine(dir, "weights.bin"), "x");
            Assert.Equal(Path.Combine(dir, "weights.bin"), BackendManager.ModelFile(dir));
            File.WriteAllText(Path.Combine(dir, "m.gguf"), "x");
            Assert.Equal(Path.Combine(dir, "m.gguf"), BackendManager.ModelFile(dir));
        }
        finally
        {
            Directory.Delete(dir, true);
        }
    }
}

public class GpuDetectTests
{
    [Fact]
    public void PrefersDiscreteAdapters()
    {
        Assert.Equal((GpuVendor.Nvidia, "NVIDIA GeForce RTX 4080"),
            GpuDetect.FromAdapterNames(new[] { "Intel(R) UHD Graphics 770", "NVIDIA GeForce RTX 4080" }));
        Assert.Equal((GpuVendor.Amd, "AMD Radeon RX 7900 XTX"),
            GpuDetect.FromAdapterNames(new[] { "Intel(R) Arc(TM) Graphics", "AMD Radeon RX 7900 XTX\r" }));
        Assert.Equal(GpuVendor.Intel, GpuDetect.FromAdapterNames(new[] { "Intel(R) Arc(TM) A770" })?.Vendor);
        Assert.Null(GpuDetect.FromAdapterNames(new[] { "Microsoft Basic Display Adapter", "" }));
    }
}

public class ConfigAndProtoTests
{
    [Fact]
    public void ParsesConfigWithDefaults()
    {
        var c = NodeConfig.Parse("""{"node_id":"n1","limits":{"gpu_power_pct":60}}""");
        Assert.Equal("n1", c.NodeId);
        Assert.Equal(60, c.Limits.GpuPowerPct);
        Assert.Null(c.Limits.GpuLayers);
        Assert.Equal(8192u, c.Limits.MaxContext);
    }

    [Fact]
    public void RejectsMalformedConfig()
    {
        Assert.ThrowsAny<JsonException>(() => NodeConfig.Parse("{ not json"));
    }

    [Fact]
    public void DoneCarriesFinishReasonOnlyWhenSet()
    {
        var withReason = MessageCodec.Encode(MessageType.Done, new Done { RequestId = "r", FinishReason = "length" });
        Assert.Contains("\"finish_reason\":\"length\"", withReason);
        var without = MessageCodec.Encode(MessageType.Done, new Done { RequestId = "r" });
        Assert.DoesNotContain("finish_reason", without);
    }
}
