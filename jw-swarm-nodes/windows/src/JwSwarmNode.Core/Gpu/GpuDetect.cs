using System.Diagnostics;
using JwSwarmNode.Core.Proto;

namespace JwSwarmNode.Core.Gpu;

/// <summary>
/// Detects the local GPU vendor and name: <c>nvidia-smi</c> first, then the
/// display adapters Windows reports. Discrete NVIDIA/AMD cards win over Intel.
/// </summary>
public static class GpuDetect
{
    private static (string Vendor, string Name)? _cached;

    public static string Vendor() => Detect().Vendor;

    public static string Name(string vendor) => Detect().Name;

    public static (string Vendor, string Name) Detect()
    {
        if (_cached is { } c) return c;
        (string, string) result;
        if (TryRun("nvidia-smi", "--query-gpu=name --format=csv,noheader,nounits", out var smi)
            && smi.Split('\n').FirstOrDefault()?.Trim() is { Length: > 0 } nvName)
        {
            result = (GpuVendor.Nvidia, nvName);
        }
        else
        {
            TryRun("powershell",
                "-NoProfile -NonInteractive -Command \"Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name }\"",
                out var adapters);
            // No recognised GPU: register as NVIDIA so the node still gets the
            // GGUF catalog variants; llama.cpp then runs on the CPU.
            result = FromAdapterNames(adapters.Split('\n')) ?? (GpuVendor.Nvidia, "CPU");
        }
        _cached = result;
        return result;
    }

    /// <summary>Picks the best adapter from Win32_VideoController names.</summary>
    internal static (string Vendor, string Name)? FromAdapterNames(IEnumerable<string> names)
    {
        var list = names.Select(n => n.Trim()).Where(n => n.Length > 0).ToList();
        foreach (var (vendor, keys) in new[]
                 {
                     (GpuVendor.Nvidia, new[] { "NVIDIA" }),
                     (GpuVendor.Amd, new[] { "AMD", "Radeon" }),
                     (GpuVendor.Intel, new[] { "Intel" }),
                 })
        {
            var match = list.FirstOrDefault(n => keys.Any(k => n.Contains(k, StringComparison.OrdinalIgnoreCase)));
            if (match is not null) return (vendor, match);
        }
        return null;
    }

    internal static bool TryRun(string file, string args, out string output)
    {
        output = "";
        try
        {
            var psi = new ProcessStartInfo
            {
                FileName = file,
                Arguments = args,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            using var proc = Process.Start(psi);
            if (proc is null) return false;
            output = proc.StandardOutput.ReadToEnd();
            proc.WaitForExit(5000);
            return proc.HasExited && proc.ExitCode == 0;
        }
        catch (Exception)
        {
            return false;
        }
    }
}
