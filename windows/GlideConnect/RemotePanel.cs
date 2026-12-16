using Microsoft.UI.Input;
using Microsoft.UI.Xaml.Controls;

namespace GlideConnect;

/// <summary>
/// Where the PC's picture is drawn: glide_native presents into this panel's
/// swap chain, and the PC's cursor is shown over it.
/// </summary>
public sealed partial class RemotePanel : SwapChainPanel
{
    readonly Dictionary<nint, InputCursor> cursors = [];

    /// <summary>The panel's own COM object, for gn_attach.</summary>
    public nint NativePointer => ((WinRT.IWinRTObject)this).NativeObject.ThisPtr;

    /// <summary>Shows one of the session's cursors (handles from GN_EV_CURSOR).</summary>
    public void SetCursor(nint handle)
    {
        if (!cursors.TryGetValue(handle, out var cursor))
        {
            cursor = Native.CursorFromHandle(handle) ?? InputSystemCursor.Create(InputSystemCursorShape.Arrow);
            cursors[handle] = cursor;
        }
        ProtectedCursor = cursor;
    }

    /// <summary>Back to the arrow: the session's cursor handles go with it.</summary>
    public void ResetCursors()
    {
        ProtectedCursor = null;
        foreach (var c in cursors.Values) (c as IDisposable)?.Dispose();
        cursors.Clear();
    }
}
