using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;

namespace GlideConnect;

static class Program
{
    /// <summary>
    /// Held while the app runs: a second copy brings this one forward instead,
    /// and the setup waits for it to go before replacing the app's files.
    /// </summary>
    static Mutex? running;

    /// <summary>Set by a second copy started with --sharing (the tray icon's): show Settings › Sharing.</summary>
    public const string ShowSharingEvent = @"Local\GlideConnectShowSharing";

    /// <summary>Started with --sharing: open on Settings, where Sharing is.</summary>
    public static bool OpenSharing { get; private set; }

    [STAThread]
    static int Main(string[] args)
    {
        OpenSharing = args.Contains("--sharing");
        running = new Mutex(false, @"Local\GlideConnect", out var first);
        if (!first && !TestHook.Active)
        {
            if (OpenSharing && EventWaitHandle.TryOpenExisting(ShowSharingEvent, out var show))
            {
                using (show) show.Set();
            }
            BringOtherForward();
            return 0;
        }
        WinRT.ComWrappersSupport.InitializeComWrappers();
        Application.Start(p =>
        {
            SynchronizationContext.SetSynchronizationContext(new DispatcherQueueSynchronizationContext(DispatcherQueue.GetForCurrentThread()));
            new App();
        });
        GC.KeepAlive(running);
        return App.ExitCode;
    }

    static void BringOtherForward()
    {
        using var self = System.Diagnostics.Process.GetCurrentProcess();
        foreach (var p in System.Diagnostics.Process.GetProcessesByName(self.ProcessName))
        {
            using (p)
            {
                if (p.Id == self.Id || p.MainWindowHandle == 0) continue;
                if (Native.IsIconic(p.MainWindowHandle)) Native.ShowWindow(p.MainWindowHandle, Native.SwRestore);
                Native.SetForegroundWindow(p.MainWindowHandle);
                return;
            }
        }
    }
}
