using JwSwarmNode.Core.Proto;

namespace JwSwarmNode.Core.Config;

/// <summary>Sleep-window evaluation and the drain state machine (mirrors the Linux node).</summary>
public static class Scheduling
{
    /// <summary>
    /// Whether the awake window applies at <paramref name="now"/>. Empty,
    /// unparsable or equal bounds mean always awake; windows may wrap midnight.
    /// </summary>
    public static bool IsWithinWindow(Schedule schedule, DateTime now)
    {
        var from = ParseHhmm(schedule.AwakeFrom);
        var until = ParseHhmm(schedule.AwakeUntil);
        if (from is null || until is null || from == until) return true;
        var cur = now.Hour * 60 + now.Minute;
        return from < until
            ? cur >= from && cur < until
            : cur >= from || cur < until;
    }

    /// <summary>Minutes since midnight for "HH:MM", or null.</summary>
    public static int? ParseHhmm(string? value)
    {
        var parts = (value ?? "").Trim().Split(':');
        if (parts.Length != 2
            || !int.TryParse(parts[0], out var h)
            || !int.TryParse(parts[1], out var m)
            || h is < 0 or > 23 || m is < 0 or > 59)
        {
            return null;
        }
        return h * 60 + m;
    }

    /// <summary>
    /// Next schedule state. Leaving the awake window reports "draining" (the
    /// Fleet Manager stops routing here) until in-flight requests finish.
    /// </summary>
    public static string Next(string current, bool wantAwake, int inFlight)
    {
        if (wantAwake) return ScheduleStateValue.Awake;
        if (inFlight > 0 && current != ScheduleStateValue.Asleep) return ScheduleStateValue.Draining;
        return ScheduleStateValue.Asleep;
    }
}
