using System.ComponentModel;
using System.Diagnostics;
using System.IO.Pipes;
using System.Text.Json;
using Microsoft.Win32;

namespace GlideConnect;

/// <summary>
/// Settings › Sharing: this PC as a host. glide.exe comes inside the app and
/// installs itself as the Glide service (one prompt for administrator rights);
/// the service answers JSON requests on its control pipe, as it does for its
/// tray icon (crates/glide-host/src/win/control.rs): a u32 length, then the JSON.
/// </summary>
static class Sharing
{
    const string Pipe = "glide-control";

    /// <summary>glide.exe beside the app, which turns sharing on.</summary>
    public static string BundledExe => Path.Combine(AppContext.BaseDirectory, "glide.exe");

    /// <summary>The service's own copy, which turns it off.</summary>
    public static string InstalledExe =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), "Glide", "glide.exe");

    /// <summary>The Glide service is installed on this PC.</summary>
    public static bool On
    {
        get
        {
            try
            {
                using var key = Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Services\Glide");
                return key != null;
            }
            catch (Exception e) when (e is System.Security.SecurityException or UnauthorizedAccessException or IOException)
            {
                return File.Exists(InstalledExe);
            }
        }
    }

    /// <summary>This copy of the app can share the PC (a build without glide.exe can only show it).</summary>
    public static bool Available => File.Exists(BundledExe) || On;

    /// <summary>A request to the service; its answer, the status as JSON. Throws when it isn't running.</summary>
    public static Task<JsonElement> RequestAsync(string cmd, Action<Utf8JsonWriter>? fields = null) => Task.Run(async () =>
    {
        var body = new MemoryStream();
        using (var w = new Utf8JsonWriter(body))
        {
            w.WriteStartObject();
            w.WriteString("cmd", cmd);
            fields?.Invoke(w);
            w.WriteEndObject();
        }
        using var pipe = new NamedPipeClientStream(".", Pipe, PipeDirection.InOut);
        await pipe.ConnectAsync(2000);
        var frame = new byte[4 + body.Length];
        BitConverter.TryWriteBytes(frame.AsSpan(0, 4), (uint)body.Length);
        body.ToArray().CopyTo(frame, 4);
        await pipe.WriteAsync(frame);
        await pipe.FlushAsync();
        var head = new byte[4];
        await pipe.ReadExactlyAsync(head);
        var length = BitConverter.ToUInt32(head);
        if (length > 1 << 20) throw new InvalidDataException("answer too long");
        var answer = new byte[length];
        await pipe.ReadExactlyAsync(answer);
        using var doc = JsonDocument.Parse(answer);
        return doc.RootElement.Clone();
    });

    /// <summary>
    /// Installs the service from the glide.exe inside the app, then starts its
    /// tray icon, which shows when someone is connected. False if it was
    /// declined or failed.
    /// </summary>
    public static async Task<bool> TurnOnAsync()
    {
        if (!await RunElevatedAsync(BundledExe, "--install --with-app")) return false;
        try
        {
            Process.Start(new ProcessStartInfo(InstalledExe, "--tray") { UseShellExecute = false })?.Dispose();
        }
        catch (Win32Exception e)
        {
            Native.Log($"sharing: tray: {e.Message}");
        }
        return true;
    }

    /// <summary>
    /// Removes the service, keeping its ID, password and paired devices for
    /// when sharing is turned on again.
    /// </summary>
    public static Task<bool> TurnOffAsync() => RunElevatedAsync(InstalledExe, "--uninstall --quiet --keep-data");

    static async Task<bool> RunElevatedAsync(string exe, string args)
    {
        try
        {
            using var p = Process.Start(new ProcessStartInfo(exe, args) { UseShellExecute = true, Verb = "runas" });
            if (p == null) return false;
            await p.WaitForExitAsync();
            Native.Log($"sharing: glide.exe {args}: exit {p.ExitCode}");
            return p.ExitCode == 0;
        }
        catch (Win32Exception e)
        {
            // 1223: the person chose No.
            Native.Log($"sharing: glide.exe {args}: {e.NativeErrorCode} {e.Message}");
            return false;
        }
    }
}

/// <summary>The service's answer to a request, as Settings › Sharing shows it.</summary>
sealed class SharingStatus
{
    public string Id = "";
    public bool Online;
    public string? Error;
    public string? Session;
    public bool HasPassword;
    public bool AllowNewDevices;
    public List<(string Key, string Name, long LastSeen)> Devices = [];
    public string? Relay;
    public bool BuiltInRelay = true;
    public string Version = "";

    /// <summary>A build without a relay that has none set yet.</summary>
    public bool NeedsRelay =>
        !BuiltInRelay && !(Relay ?? "").StartsWith("http", StringComparison.Ordinal) || (Relay ?? "").Contains("relay.invalid");

    public static SharingStatus From(JsonElement e)
    {
        static string? Str(JsonElement e, string name) =>
            e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() : null;
        static bool Bool(JsonElement e, string name, bool fallback) =>
            e.TryGetProperty(name, out var v) && v.ValueKind is JsonValueKind.True or JsonValueKind.False ? v.GetBoolean() : fallback;

        var s = new SharingStatus
        {
            Id = Str(e, "id") ?? "",
            Online = Bool(e, "online", false),
            Error = Str(e, "error"),
            HasPassword = Bool(e, "has_password", false),
            AllowNewDevices = Bool(e, "allow_new_devices", true),
            Relay = Str(e, "relay"),
            BuiltInRelay = Bool(e, "built_in_relay", true),
            Version = Str(e, "version") ?? "",
        };
        if (e.TryGetProperty("session", out var session) && session.ValueKind == JsonValueKind.Object)
            s.Session = Str(session, "name") ?? "a device";
        if (e.TryGetProperty("devices", out var devices) && devices.ValueKind == JsonValueKind.Array)
        {
            foreach (var d in devices.EnumerateArray())
            {
                var lastSeen = d.TryGetProperty("last_seen", out var l) && l.ValueKind == JsonValueKind.Number ? l.GetInt64() : 0;
                s.Devices.Add((Str(d, "key") ?? "", Str(d, "name") ?? "", lastSeen));
            }
        }
        return s;
    }

    /// <summary>"Used 3 days ago", as the Mac words it.</summary>
    public static string Used(long lastSeen)
    {
        if (lastSeen <= 0) return "Never used";
        var s = DateTimeOffset.UtcNow.ToUnixTimeSeconds() - lastSeen;
        if (s < 120) return "Used just now";
        if (s < 3600) return $"Used {(int)Math.Round(s / 60.0)} min ago";
        if (s < 86400) return $"Used {(int)Math.Round(s / 3600.0)} h ago";
        var d = (int)Math.Round(s / 86400.0);
        return d == 1 ? "Used yesterday" : $"Used {d} days ago";
    }
}
