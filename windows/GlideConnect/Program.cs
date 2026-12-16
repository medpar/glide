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

    [STAThread]
    static int Main()
    {
        running = new Mutex(false, @"Local\GlideConnect", out var first);
        if (!first && !TestHook.Active)
        {
            BringOtherForward();
            return 0;
        }
        WinRT.ComWrappersSupport.InitializeComWrappers();
        Application.Start(_ =>
        {
            SynchronizationContext.SetSynchronizationContext(new DispatcherQueueSynchronizationContext(DispatcherQueue.GetForCurrentThread()));
            _ = new App();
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
