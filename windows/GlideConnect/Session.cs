using System.Runtime.InteropServices;
using Microsoft.UI.Dispatching;

namespace GlideConnect;

/// <summary>
/// One connection to a PC through glide_native: its events arrive on the UI
/// thread, and none after Dispose.
/// </summary>
sealed unsafe class Session : IDisposable
{
    nint conn;
    GCHandle self;
    readonly DispatcherQueue queue;
    readonly Action<uint, string> onEvent;
    bool closed;

    public Session(string config, DispatcherQueue queue, Action<uint, string> onEvent)
    {
        this.queue = queue;
        this.onEvent = onEvent;
        self = GCHandle.Alloc(this);
        conn = Native.gn_open(config, &OnEvent, GCHandle.ToIntPtr(self));
    }

    /// <summary>Runs on Glide's threads: the event is copied and handed to the UI thread.</summary>
    [UnmanagedCallersOnly]
    static void OnEvent(nint ctx, uint kind, byte* json)
    {
        try
        {
            if (GCHandle.FromIntPtr(ctx).Target is not Session s) return;
            var text = json == null ? "" : Marshal.PtrToStringUTF8((nint)json) ?? "";
            s.queue.TryEnqueue(() =>
            {
                if (!s.closed) s.onEvent(kind, text);
            });
        }
        catch (Exception e)
        {
            Native.Log($"session event: {e.Message}");
        }
    }

    nint Glide => Native.gn_session(conn);

    public int Attach(nint panel) => Native.gn_attach(conn, panel);

    public void Resize(uint width, uint height, float scaleX, float scaleY) => Native.gn_resize(conn, width, height, scaleX, scaleY);

    public void Visible(bool visible) => Native.gn_visible(conn, visible);

    public void Pointer(uint kind, byte button, float x, float y) => Native.gn_pointer(conn, kind, button, x, y);

    public void Wheel(short dx, short dy) => Native.glide_wheel(Glide, dx, dy);

    public void Keyboard(nint hwnd, bool capture) => Native.gn_keyboard(conn, hwnd, capture);

    public void Password(string password) => Native.glide_password(Glide, password);

    public void Command(string json) => Native.glide_command(Glide, json);

    public string? Stats() => Native.Take(Native.gn_stats(conn));

    /// <summary>Blocks for seconds: call it off the UI thread.</summary>
    public string? Probe(uint presses, ushort key, ushort undo) => Native.Take(Native.gn_probe(conn, presses, key, undo));

    public void Dispose()
    {
        if (closed) return;
        closed = true;
        Native.gn_close(conn);
        conn = 0;
        self.Free();
    }
}
