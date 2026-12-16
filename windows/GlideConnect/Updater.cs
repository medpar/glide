using System.Diagnostics;
using System.Text.Json;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;

namespace GlideConnect;

/// <summary>
/// Glide Connect's own updates: checked at launch and every hour against the
/// signed "windows-client" manifest on the relay (glide_native checks the
/// signature and the download). A new setup installs silently when no session
/// is open and the main window isn't in use, or when the app quits.
/// </summary>
static class Updater
{
    static DispatcherQueueTimer? timer;
    static DateTime lastCheck = DateTime.MinValue;
    static bool busy;
    /// <summary>A downloaded setup, waiting for a moment nobody is connected.</summary>
    static string? ready;
    static string? readyVersion;

    public static void Start()
    {
        timer = DispatcherQueue.GetForCurrentThread().CreateTimer();
        timer.Interval = TimeSpan.FromMinutes(1);
        timer.Tick += (_, _) => Tick();
        timer.Start();
        _ = CheckAsync(false);
    }

    static void Tick()
    {
        if (DateTime.UtcNow - lastCheck >= TimeSpan.FromHours(1)) _ = CheckAsync(false);
        else if (ready != null && App.Store.Prefs.AutoUpdate && Idle()) Install(relaunch: true);
    }

    /// <summary>No session open, and the main window closed or in the background.</summary>
    static bool Idle() => App.Sessions.Count == 0 && (App.Home is not { } home || Native.GetForegroundWindow() != home.Hwnd);

    /// <summary>Looks for a newer version and, when allowed, installs it. Returns what happened, for Settings.</summary>
    public static async Task<string> CheckAsync(bool userAsked)
    {
        if (busy) return "Checking for updates…";
        busy = true;
        lastCheck = DateTime.UtcNow;
        try
        {
            var relay = App.Store.Relay;
            var manifest = await Task.Run(() => Native.Take(Native.gn_update_check(relay)));
            if (manifest == null) return "Couldn't check for updates.";
            var version = VersionOf(manifest);
            if (version == null) return "Glide Connect is up to date.";
            if (!userAsked && !App.Store.Prefs.AutoUpdate) return $"Version {version} is available.";
            var path = Path.Combine(Store.Folder, "Updates", $"GlideConnectSetup-{version}.exe");
            if (!File.Exists(path) && !await Task.Run(() => Native.gn_update_download(manifest, path)))
                return "Couldn't download the update.";
            ready = path;
            readyVersion = version;
            RemoveOthers(path);
            if (App.Sessions.Count == 0 && (userAsked || Idle()))
            {
                Install(relaunch: true);
                return $"Installing version {version}…";
            }
            return $"Version {version} installs when no session is open.";
        }
        finally
        {
            busy = false;
        }
    }

    static string? VersionOf(string manifest)
    {
        using var doc = JsonDocument.Parse(manifest);
        return doc.RootElement.TryGetProperty("version", out var v) ? v.GetString() : null;
    }

    static void RemoveOthers(string keep)
    {
        foreach (var f in Directory.EnumerateFiles(Path.GetDirectoryName(keep)!))
        {
            if (!string.Equals(f, keep, StringComparison.OrdinalIgnoreCase))
            {
                try { File.Delete(f); } catch (IOException) { } catch (UnauthorizedAccessException) { }
            }
        }
    }

    /// <summary>Runs the setup, which waits for this process to end.</summary>
    static void Install(bool relaunch)
    {
        if (ready == null) return;
        var args = $"/silent /wait {Environment.ProcessId}" + (relaunch ? " /relaunch" : "");
        try
        {
            Process.Start(new ProcessStartInfo(ready, args) { UseShellExecute = false })?.Dispose();
        }
        catch (Exception e) when (e is System.ComponentModel.Win32Exception or IOException)
        {
            Native.Log($"update {readyVersion}: {e.Message}");
            return;
        }
        Native.Log($"installing {readyVersion}");
        ready = null;
        if (relaunch) Application.Current.Exit();
    }

    public static void InstallOnExit()
    {
        if (App.Store.Prefs.AutoUpdate) Install(relaunch: false);
    }
}
