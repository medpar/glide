using Microsoft.UI.Xaml;

namespace GlideConnect;

public partial class App : Application
{
    public static Store Store { get; } = new();

    public static MainWindow? Home { get; private set; }

    static readonly List<SessionWindow> sessions = [];

    public static IReadOnlyList<SessionWindow> Sessions => sessions;

    /// <summary>The process's exit code (test runs).</summary>
    public static int ExitCode { get; set; }

    static bool? hevc;

    /// <summary>This computer decodes HEVC on its GPU.</summary>
    public static bool HevcSupported => hevc ??= Native.gn_hevc_supported();

    static string? os;

    /// <summary>"Windows 11 Pro 24H2", as the PCs see it.</summary>
    public static string OsName => os ??= Native.Take(Native.gn_os_name()) ?? "Windows";

    public App()
    {
        InitializeComponent();
        UnhandledException += (_, e) => Native.Log($"unhandled: {e.Exception}");
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        Native.gn_log_to(Path.Combine(Store.Folder, "Logs"));
        Native.Log($"Glide {Native.Version} on {OsName}");
        Store.Load();
        StatusPoller.Start();
        if (TestHook.Active)
        {
            TestHook.Run();
            return;
        }
        var home = ShowHome();
        if (Program.OpenSharing) home.ShowSettings();
        WatchForSharing();
        Updater.Start();
    }

    /// <summary>The tray icon of the PC's sharing service opens Settings › Sharing in this copy.</summary>
    static void WatchForSharing()
    {
        var queue = Microsoft.UI.Dispatching.DispatcherQueue.GetForCurrentThread();
        var show = new EventWaitHandle(false, EventResetMode.AutoReset, Program.ShowSharingEvent);
        new Thread(() =>
        {
            while (show.WaitOne()) queue.TryEnqueue(() => ShowHome().ShowSettings());
        }) { IsBackground = true, Name = "show sharing" }.Start();
    }

    public static MainWindow ShowHome()
    {
        if (Home == null)
        {
            var home = new MainWindow();
            home.Closed += (_, _) =>
            {
                Home = null;
                WindowClosed();
            };
            Home = home;
        }
        Home.Activate();
        return Home;
    }

    /// <summary>Opens a session with a saved PC, or brings its window forward.</summary>
    public static SessionWindow? Connect(string pcId)
    {
        if (sessions.Find(s => s.PcId == pcId) is { } open)
        {
            open.Activate();
            return open;
        }
        if (Store.Get(pcId) is not { } pc) return null;
        var w = new SessionWindow(pc);
        sessions.Add(w);
        w.Closed += (_, _) =>
        {
            sessions.Remove(w);
            WindowClosed();
        };
        w.Activate();
        return w;
    }

    /// <summary>The app ends with its last window; a downloaded update installs then.</summary>
    static void WindowClosed()
    {
        if (Home != null || sessions.Count > 0 || TestHook.Active) return;
        Updater.InstallOnExit();
        Current.Exit();
    }
}
