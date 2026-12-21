using System.Diagnostics;
using System.Text.Json;
using Microsoft.UI.Xaml;

namespace GlideConnect;

/// <summary>
/// Test runs on CI, driven by environment variables and inert without them.
/// GLIDE_CONNECT_TEST_OUT names a folder: the app keeps its data there, takes
/// screenshots of its windows with made-up PCs (…_UI=1), connects to a
/// throwaway test host (…_ID on …_RELAY, answering its password prompt with
/// …_PASSWORD), measures, writes result.json and exits: 0 when the picture came.
/// …_SHARING=1 checks Settings › Sharing against the installed Glide service.
/// </summary>
static class TestHook
{
    static string? Env(string name) =>
        Environment.GetEnvironmentVariable("GLIDE_CONNECT_TEST_" + name) is { Length: > 0 } v ? v : null;

    public static string? Out { get; } = Env("OUT");

    public static bool Active => Out != null;

    public static string? Relay { get; } = Active ? Env("RELAY") : null;

    static string? Password { get; } = Active ? Env("PASSWORD") : null;

    /// <summary>
    /// The host runs on this computer and captures its screen: the session
    /// window stays out of the picture, the keyboard isn't captured (the host's
    /// keys would come back), and the PC keeps its resolution, clipboard and sound.
    /// </summary>
    public static bool SameMachine { get; } = Active && Env("SAME_MACHINE") == "1";

    static readonly TestResult result = new();

    public static async void Run()
    {
        result.Version = Native.Version;
        result.Os = App.OsName;
        result.HevcSupported = App.HevcSupported;
        try
        {
            Directory.CreateDirectory(Out!);
            if (Env("UI") == "1") await Ui();
            if (Env("SHARING") == "1") await SharingPage();
            if (Env("ID") is { } id) await Connect(id);
        }
        catch (Exception e)
        {
            result.Error = e.ToString();
        }
        App.ExitCode = result.Error == null ? 0 : 1;
        File.WriteAllText(Path.Combine(Out!, "result.json"), JsonSerializer.Serialize(result, Json.Default.TestResult));
        Application.Current.Exit();
    }

    /// <summary>The main window, Add PC and Settings, with a few made-up PCs.</summary>
    static async Task Ui()
    {
        var now = DateTimeOffset.Now;
        (string Name, string Id, bool Favorite, DateTimeOffset? Last, bool? Online)[] samples =
        [
            ("Studio PC", "418027365", true, now.AddHours(-2), true),
            ("Office Desktop", "530981274", false, now.AddDays(-3), false),
            ("Living Room", "672140958", true, now.AddMinutes(-25), true),
            ("Build Server", "795302816", false, null, null),
        ];
        foreach (var s in samples)
        {
            App.Store.Upsert(new Pc { HostId = s.Id, FriendlyName = s.Name, Favorite = s.Favorite, LastConnected = s.Last });
            if (s.Online is { } online) App.Store.SetOnline(s.Id, online);
        }
        var home = App.ShowHome();
        await Task.Delay(2000);
        Shot(home.Hwnd, "main.png");
        var dialog = home.OpenPcDialog(null);
        await Task.Delay(1000);
        Shot(home.Hwnd, "add-pc.png");
        dialog?.Hide();
        await Task.Delay(500);
        home.ShowSettings();
        await Task.Delay(1000);
        Shot(home.Hwnd, "settings.png");
        home.ShowDevices();
    }

    /// <summary>
    /// Settings › Sharing with the service installed: its ID, then online on
    /// the test relay, which the page hands to it.
    /// </summary>
    static async Task SharingPage()
    {
        var home = App.ShowHome();
        home.ShowSettings();
        await Task.Delay(1000);
        // A window that was already open, too, as when the tray icon opens Sharing.
        home.ShowSettings();
        var clock = Stopwatch.StartNew();
        while (home.SharingNow is not { Online: true } && clock.Elapsed < TimeSpan.FromSeconds(90)) await Task.Delay(500);
        await Task.Delay(1000);
        Shot(home.Hwnd, "sharing.png");
        var s = home.SharingNow;
        result.SharingId = s?.Id;
        result.SharingOnline = s?.Online == true;
        if (s is not { Id.Length: > 0 }) result.Error = "Settings › Sharing has no ID from the service";
        else if (!s.Online) result.Error = $"the service isn't online: {s.Error ?? "no error"}, relay {s.Relay}";
        home.ShowDevices();
    }

    /// <summary>A session with the test host: the time to the first picture, screenshots and numbers.</summary>
    static async Task Connect(string id)
    {
        var pc = new Pc
        {
            HostId = id,
            FriendlyName = Env("NAME") ?? "Test PC",
            FitToWindow = !SameMachine,
            Clipboard = SameMachine ? "Disabled" : "Bidirectional",
            Sound = SameMachine ? "OnRemote" : "OnThisMac",
        };
        App.Store.Upsert(pc);
        var clock = Stopwatch.StartNew();
        var w = App.Connect(pc.Id) ?? throw new InvalidOperationException("no session window");
        while (!w.HasPicture && w.Failure == null && clock.Elapsed < TimeSpan.FromSeconds(60)) await Task.Delay(50);
        if (!w.HasPicture)
        {
            Shot(w.Hwnd, "session.png");
            result.Error = w.Failure ?? "no picture within 60 s";
            return;
        }
        result.Connected = true;
        result.SecondsToPicture = Math.Round(clock.Elapsed.TotalSeconds, 2);
        if (SameMachine) BesideNotepad(w);

        await Task.Delay(TimeSpan.FromSeconds(double.TryParse(Env("SECONDS"), out var s) ? s : 5));
        Shot(w.Hwnd, "session.png");
        w.ShowInfo();
        await Task.Delay(1500);
        Shot(w.Hwnd, "info.png");
        w.HideInfo();
        await Task.Delay(500);

        if (uint.TryParse(Env("PROBE"), out var presses) && presses > 0)
        {
            // "a" typed on the PC and erased again (set-1 scancodes).
            result.Probe = await Task.Run(() => w.Probe(presses, 0x1E, 0x0E));
        }
        if (Env("FULLSCREEN") == "1")
        {
            w.ToggleFullScreen();
            await Task.Delay(3000);
            Shot(w.Hwnd, "fullscreen.png");
            w.ToggleFullScreen();
            await Task.Delay(1000);
        }
        result.Render = w.Rendering();
        result.Stats = w.LastStats;
        if (w.Failure is { } failure) result.Error = failure;
        w.Close();
    }

    /// <summary>
    /// Notepad on the left half of the screen and in front, where the host
    /// types; the session on the right half.
    /// </summary>
    static void BesideNotepad(SessionWindow w)
    {
        var notepad = Native.FindWindowW("Notepad", null);
        if (notepad == 0)
        {
            Native.Log("test: Notepad isn't open");
            return;
        }
        var area = Microsoft.UI.Windowing.DisplayArea.Primary.WorkArea;
        var half = area.Width / 2;
        Native.MoveWindow(notepad, area.X, area.Y, half, area.Height, true);
        w.AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(area.X + half, area.Y, area.Width - half, area.Height));
        Native.SetForegroundWindow(notepad);
    }

    /// <summary>The password prompt: a screenshot, then the test password typed in.</summary>
    public static async void PasswordShown(SessionWindow w, bool wrong)
    {
        if (Password == null || wrong) return;
        await Task.Delay(1000);
        Shot(w.Hwnd, "password.png");
        w.EnterPassword(Password);
    }

    static void Shot(nint hwnd, string name)
    {
        var path = Path.Combine(Out!, name);
        if (Native.gn_screenshot(hwnd, path)) result.Screenshots.Add(name);
        else Native.Log($"test: no screenshot {name}");
    }
}
