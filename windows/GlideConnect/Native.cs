using System.Runtime.InteropServices;
using Microsoft.UI.Input;

namespace GlideConnect;

/// <summary>
/// glide_native.dll (crates/glide-native/include/glide_native.h): glide-client's
/// C API and the Windows parts of a session, plus the few Win32 calls the app makes.
/// </summary>
static unsafe partial class Native
{
    const string Dll = "glide_native";

    public const uint EvStatus = 1, EvConnected = 2, EvHostInfo = 3, EvStats = 5, EvPath = 6, EvDisconnected = 7;
    public const uint EvPicture = 100, EvCursor = 101;

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial nint gn_open(string config, delegate* unmanaged<nint, uint, byte*, void> onEvent, nint ctx);

    [LibraryImport(Dll)]
    public static partial nint gn_session(nint conn);

    [LibraryImport(Dll)]
    public static partial int gn_attach(nint conn, nint panel);

    [LibraryImport(Dll)]
    public static partial void gn_resize(nint conn, uint width, uint height, float scaleX, float scaleY);

    [LibraryImport(Dll)]
    public static partial void gn_visible(nint conn, [MarshalAs(UnmanagedType.U1)] bool visible);

    [LibraryImport(Dll)]
    public static partial void gn_pointer(nint conn, uint kind, byte button, float x, float y);

    [LibraryImport(Dll)]
    public static partial void gn_keyboard(nint conn, nint hwnd, [MarshalAs(UnmanagedType.U1)] bool capture);

    [LibraryImport(Dll)]
    public static partial void gn_close(nint conn);

    [LibraryImport(Dll)]
    public static partial nint gn_stats(nint conn);

    [LibraryImport(Dll)]
    public static partial nint gn_probe(nint conn, uint n, ushort key, ushort undo);

    [LibraryImport(Dll)]
    public static partial nint gn_os_name();

    [LibraryImport(Dll)]
    [return: MarshalAs(UnmanagedType.U1)]
    public static partial bool gn_hevc_supported();

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial nint gn_protect(string text);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial nint gn_unprotect(string b64);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial void gn_log_to(string dir);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial void gn_log(string message);

    [LibraryImport(Dll)]
    public static partial uint gn_refresh_rate(nint hwnd);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    [return: MarshalAs(UnmanagedType.U1)]
    public static partial bool gn_screenshot(nint hwnd, string path);

    [LibraryImport(Dll)]
    public static partial void gn_exclude_from_capture(nint hwnd, [MarshalAs(UnmanagedType.U1)] bool exclude);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial nint gn_update_check(string relay);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    [return: MarshalAs(UnmanagedType.U1)]
    public static partial bool gn_update_download(string manifest, string path);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial void glide_password(nint session, string password);

    [LibraryImport(Dll)]
    public static partial void glide_wheel(nint session, short dx, short dy);

    [LibraryImport(Dll, StringMarshalling = StringMarshalling.Utf8)]
    public static partial void glide_command(nint session, string json);

    [LibraryImport(Dll)]
    public static partial nint glide_generate_identity();

    [LibraryImport(Dll)]
    public static partial void glide_string_free(nint s);

    [LibraryImport(Dll)]
    private static partial nint glide_version();

    [LibraryImport(Dll)]
    private static partial nint glide_default_relay();

    /// <summary>A string the DLL returned, which this frees.</summary>
    public static string? Take(nint s)
    {
        if (s == 0) return null;
        try { return Marshal.PtrToStringUTF8(s); }
        finally { glide_string_free(s); }
    }

    public static string Version { get; } = Marshal.PtrToStringUTF8(glide_version()) ?? "";

    /// <summary>The relay this build was made for.</summary>
    public static string DefaultRelay { get; } = Marshal.PtrToStringUTF8(glide_default_relay()) ?? "";

    public static void Log(string message)
    {
        try { gn_log(message); } catch (DllNotFoundException) { }
    }

    // Win32

    public const int SwRestore = 9, SwMinimize = 6;

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool SetForegroundWindow(nint hwnd);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool ShowWindow(nint hwnd, int cmd);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool IsIconic(nint hwnd);

    [LibraryImport("user32.dll")]
    public static partial nint GetForegroundWindow();

    [LibraryImport("user32.dll")]
    public static partial uint GetDpiForWindow(nint hwnd);

    [LibraryImport("user32.dll", StringMarshalling = StringMarshalling.Utf16)]
    public static partial nint FindWindowW(string? className, string? title);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool MoveWindow(nint hwnd, int x, int y, int width, int height, [MarshalAs(UnmanagedType.Bool)] bool repaint);

    [LibraryImport("combase.dll", StringMarshalling = StringMarshalling.Utf16)]
    private static partial int WindowsCreateString(string s, uint length, out nint hstring);

    [LibraryImport("combase.dll")]
    private static partial int WindowsDeleteString(nint hstring);

    [LibraryImport("combase.dll")]
    private static partial int RoGetActivationFactory(nint classId, in Guid iid, out nint factory);

    /// <summary>
    /// A WinUI cursor made from the PC's cursor (an HCURSOR from glide_native),
    /// through InputCursor's IInputCursorStaticsInterop; null if that fails.
    /// </summary>
    public static InputCursor? CursorFromHandle(nint hcursor)
    {
        const string cls = "Microsoft.UI.Input.InputCursor";
        var iid = new Guid("ac6f5065-90c4-46ce-beb7-05e138e54117");
        if (WindowsCreateString(cls, (uint)cls.Length, out var name) < 0) return null;
        try
        {
            if (RoGetActivationFactory(name, iid, out var factory) < 0 || factory == 0) return null;
            try
            {
                // IInspectable's six methods, then CreateFromHCursor(HCURSOR, IInputCursor**).
                var create = (delegate* unmanaged<nint, nint, nint*, int>)(*(void***)factory)[6];
                nint cursor = 0;
                if (create(factory, hcursor, &cursor) < 0 || cursor == 0) return null;
                try { return WinRT.MarshalInspectable<InputCursor>.FromAbi(cursor); }
                finally { Marshal.Release(cursor); }
            }
            finally { Marshal.Release(factory); }
        }
        finally { WindowsDeleteString(name); }
    }
}
