using System.Text.Json.Serialization;

namespace GlideConnect;

/// <summary>A saved PC. New fields need defaults: older files lack them.</summary>
public sealed class Pc
{
    public string Id { get; set; } = Guid.NewGuid().ToString("N");
    /// <summary>The 9-digit ID Glide shows on the PC.</summary>
    public string HostId { get; set; } = "";
    public string? FriendlyName { get; set; }
    /// <summary>The PC's own name, learned when connecting.</summary>
    public string? HostName { get; set; }
    public bool Favorite { get; set; }
    /// <summary>The PC's key from the first connection; a different one is refused.</summary>
    public string? PinnedKey { get; set; }
    public DateTimeOffset? LastConnected { get; set; }
    public bool StartFullScreen { get; set; }
    /// <summary>The PC gets a screen the size of the window, or keeps its own.</summary>
    public bool FitToWindow { get; set; } = true;
    public string Clipboard { get; set; } = "Bidirectional";
    public string Sound { get; set; } = "OnThisMac";
    public bool Reconnect { get; set; } = true;
    public bool SwapMouseButtons { get; set; }
    public uint? Display { get; set; }

    [JsonIgnore]
    public string DisplayName =>
        !string.IsNullOrWhiteSpace(FriendlyName) ? FriendlyName.Trim()
        : !string.IsNullOrWhiteSpace(HostName) ? HostName
        : FormatId(HostId);

    public Pc Copy() => (Pc)MemberwiseClone();

    /// <summary>"123 456 789", as Glide shows it on the PC.</summary>
    public static string FormatId(string id) => id.Length == 9 ? $"{id[..3]} {id[3..6]} {id[6..]}" : id;

    public static string Digits(string s) => new(s.Where(char.IsAsciiDigit).ToArray());

    public static bool ValidId(string digits) => digits.Length == 9 && digits[0] != '0';
}

/// <summary>Choices as the PC editor shows them, with the value glide-client takes.</summary>
static class Choices
{
    public static readonly (string Title, string Wire)[] Clipboard =
    [
        ("Bidirectional", "Bidirectional"),
        ("Local to Remote Only", "LocalToRemote"),
        ("Remote to Local Only", "RemoteToLocal"),
        ("Disabled", "Disabled"),
    ];

    public static readonly (string Title, string Wire)[] Sound =
    [
        ("On this computer", "OnThisMac"),
        ("On the remote PC", "OnRemote"),
    ];

    public static readonly (string Title, uint Kbps)[] Bandwidth =
    [
        ("Automatic", 0),
        ("5 Mbps", 5_000),
        ("10 Mbps", 10_000),
        ("20 Mbps", 20_000),
        ("50 Mbps", 50_000),
        ("100 Mbps", 100_000),
    ];
}

public sealed class Prefs
{
    /// <summary>How this computer appears in Glide on the PCs; the computer's name when empty.</summary>
    public string? ComputerName { get; set; }
    public bool AutoUpdate { get; set; } = true;
    public bool PreferHevc { get; set; } = true;
    public uint MaxBitrateKbps { get; set; }
    public bool AllowDirect { get; set; } = true;
    /// <summary>Empty for the relay this build was made for.</summary>
    public string? Relay { get; set; }
    public bool SortByRecent { get; set; }
}

/// <summary>glide-client's ConnectConfig.</summary>
sealed class ConnectConfig
{
    public string Relay { get; set; } = "";
    public string HostId { get; set; } = "";
    public string Identity { get; set; } = "";
    public string Name { get; set; } = "";
    public string Os { get; set; } = "";
    public string? PinnedHostKey { get; set; }
    public uint? Display { get; set; }
    public uint MaxFps { get; set; } = 60;
    public List<string> Codecs { get; set; } = [];
    public string Sound { get; set; } = "OnThisMac";
    public string Clipboard { get; set; } = "Bidirectional";
    public uint MaxBitrateKbps { get; set; }
    public uint[]? Resolution { get; set; }
    public uint ScalePercent { get; set; }
    public bool FullRange { get; set; } = true;
    public bool Direct { get; set; } = true;
}

sealed class StatusEvent
{
    public string Stage { get; set; } = "";
    public bool Wrong { get; set; }
}

sealed class DisplayInfo
{
    public uint Id { get; set; }
    public uint Width { get; set; }
    public uint Height { get; set; }
}

sealed class HostInfo
{
    public string Name { get; set; } = "";
    public string Os { get; set; } = "";
    public string Version { get; set; } = "";
    public List<DisplayInfo> Displays { get; set; } = [];
    public uint ActiveDisplay { get; set; }
    /// <summary>Normal, Locked, Secure or SignedOut.</summary>
    public string Desktop { get; set; } = "";

    /// <summary>
    /// Glide can sign in to Windows for the user: on the lock screen, and from
    /// 1.4.0 on the sign-in screen after a restart.
    /// </summary>
    [JsonIgnore]
    public bool NeedsSignIn =>
        Os.StartsWith("Windows", StringComparison.OrdinalIgnoreCase)
        && (Desktop == "Locked"
            || (Desktop == "SignedOut" && System.Version.TryParse(Version.Split('-', '+')[0], out var v) && v >= new System.Version(1, 4, 0)));
}

sealed class ConnectedEvent
{
    public HostInfo Host { get; set; } = new();
    public string HostKey { get; set; } = "";
}

sealed class HostStats
{
    public double Fps { get; set; }
    public string Encoder { get; set; } = "";
    public uint Width { get; set; }
    public uint Height { get; set; }
}

sealed class StatsEvent
{
    public string Path { get; set; } = "";
    public double RttMs { get; set; }
    public double LatencyMs { get; set; }
    public double Fps { get; set; }
    public double Kbps { get; set; }
    public HostStats? Host { get; set; }
}

sealed class PathEvent
{
    public string Path { get; set; } = "";
}

sealed class DisconnectedEvent
{
    public string Code { get; set; } = "lost";
    public string? Message { get; set; }
}

sealed class CursorEvent
{
    public long Cursor { get; set; }
}

/// <summary>gn_stats: what this computer does with the picture.</summary>
sealed class RenderStats
{
    public ulong Frames { get; set; }
    public ulong Skipped { get; set; }
    public double DecodeMs { get; set; }
    public double PresentMs { get; set; }
    public string Decoder { get; set; } = "";
}

/// <summary>gn_probe: input to picture.</summary>
sealed class ProbeResult
{
    public int Presses { get; set; }
    public double MinMs { get; set; }
    public double MedianMs { get; set; }
    public double MaxMs { get; set; }
}

/// <summary>What a test run found (TestHook).</summary>
sealed class TestResult
{
    public string Version { get; set; } = "";
    public string Os { get; set; } = "";
    public bool HevcSupported { get; set; }
    public bool Connected { get; set; }
    public double SecondsToPicture { get; set; }
    public string? Error { get; set; }
    public RenderStats? Render { get; set; }
    public StatsEvent? Stats { get; set; }
    public ProbeResult? Probe { get; set; }
    public string? SharingId { get; set; }
    public bool SharingOnline { get; set; }
    public List<string> Screenshots { get; set; } = [];
}

[JsonSourceGenerationOptions(
    PropertyNamingPolicy = JsonKnownNamingPolicy.SnakeCaseLower,
    DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    WriteIndented = true)]
[JsonSerializable(typeof(List<Pc>))]
[JsonSerializable(typeof(Prefs))]
[JsonSerializable(typeof(ConnectConfig))]
[JsonSerializable(typeof(StatusEvent))]
[JsonSerializable(typeof(ConnectedEvent))]
[JsonSerializable(typeof(HostInfo))]
[JsonSerializable(typeof(StatsEvent))]
[JsonSerializable(typeof(PathEvent))]
[JsonSerializable(typeof(DisconnectedEvent))]
[JsonSerializable(typeof(CursorEvent))]
[JsonSerializable(typeof(RenderStats))]
[JsonSerializable(typeof(ProbeResult))]
[JsonSerializable(typeof(TestResult))]
partial class Json : JsonSerializerContext
{
}
