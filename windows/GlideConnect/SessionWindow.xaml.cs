using System.Text.Json;
using System.Text.Json.Serialization.Metadata;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Input;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Windows.Graphics;

namespace GlideConnect;

/// <summary>
/// A session with one PC: its picture at the window's exact pixels and scale,
/// the mouse and keyboard going to the PC, and Windows App's overlay, menu and
/// full-screen connection bar. The connection follows the Mac app's
/// SessionController: the same stages, errors, reconnecting and fitting.
/// </summary>
public sealed partial class SessionWindow : Window
{
    const int MaxAttempts = 20;

    enum Phase { Connecting, Password, Connected, Reconnecting, Failed }

    Pc pc;
    readonly RemotePanel panel = new();
    Session? session;
    Phase phase;
    DisconnectedEvent? failure;
    bool started, connectedOnce, hasPicture, closing;
    int attempt;
    readonly DispatcherQueueTimer retryTimer, fitTimer, barTimer;
    bool fitForce;
    (uint W, uint H, uint Scale, uint Fps)? lastFit;
    bool active, menuOpen, dialogOpen, keyboard, overBar, visible = true;
    readonly HashSet<byte> held = [];
    float lastX, lastY;
    HostInfo? host;
    StatsEvent? stats;
    string path = "relay";

    public string PcId => pc.Id;

    public nint Hwnd { get; }

    public bool HasPicture => hasPicture;

    /// <summary>Why the session ended, once it has (test runs).</summary>
    public string? Failure => phase == Phase.Failed ? $"{failure?.Code}: {failure?.Message}" : null;

    internal StatsEvent? LastStats => stats;

    public SessionWindow(Pc pc)
    {
        this.pc = pc;
        InitializeComponent();
        Hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(TitleDrag);
        AppWindow.SetIcon(System.IO.Path.Combine(AppContext.BaseDirectory, "Assets", "Glide.ico"));
        ShowName();

        Stage.Children.Insert(0, panel);
        panel.PointerMoved += Panel_Pointer;
        panel.PointerPressed += Panel_Pointer;
        panel.PointerReleased += Panel_Pointer;
        panel.PointerWheelChanged += Panel_Wheel;
        panel.PointerCaptureLost += Panel_CaptureLost;
        panel.PointerCanceled += Panel_CaptureLost;
        panel.SizeChanged += (_, _) => PanelResized();
        panel.CompositionScaleChanged += (_, _) => PanelResized();

        retryTimer = DispatcherQueue.CreateTimer();
        retryTimer.IsRepeating = false;
        retryTimer.Tick += (_, _) => Connect();
        fitTimer = DispatcherQueue.CreateTimer();
        fitTimer.IsRepeating = false;
        fitTimer.Tick += (_, _) => SendFit();
        barTimer = DispatcherQueue.CreateTimer();
        barTimer.IsRepeating = false;
        barTimer.Interval = TimeSpan.FromSeconds(1);
        barTimer.Tick += (_, _) =>
        {
            if (PinButton.IsChecked != true && !overBar && !menuOpen) ShowBar(false);
        };

        Activated += Window_Activated;
        VisibilityChanged += (_, e) => SetVisible(e.Visible && !Native.IsIconic(Hwnd));
        AppWindow.Changed += AppWindow_Changed;
        Closed += Window_Closed;

        Place();
        if (pc.StartFullScreen) AppWindow.SetPresenter(AppWindowPresenterKind.FullScreen);
        ApplyPresenter();
        ShowPhase(Phase.Connecting, "Connecting…");
        // A PC on this same computer would film this window inside its own picture.
        if (TestHook.SameMachine) Native.gn_exclude_from_capture(Hwnd, true);
    }

    /// <summary>A 16:10 window of 1280 × 800 at the screen's scale, within the screen.</summary>
    void Place()
    {
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        var scale = Native.GetDpiForWindow(Hwnd) / 96.0;
        var width = (int)Math.Min(1280 * scale, area.Width * 0.9);
        var height = (int)Math.Min((800 + 32) * scale, area.Height * 0.9);
        AppWindow.ResizeClient(new SizeInt32(width, height));
        var size = AppWindow.Size;
        AppWindow.Move(new PointInt32(area.X + (area.Width - size.Width) / 2, area.Y + (area.Height - size.Height) / 2));
    }

    void ShowName()
    {
        Title = pc.DisplayName;
        TitleText.Text = pc.DisplayName;
        BarTitle.Text = pc.DisplayName;
    }

    // Connecting

    void Connect()
    {
        retryTimer.Stop();
        EndSession();
        pc = App.Store.Get(pc.Id) ?? pc;
        hasPicture = false;
        session = new Session(JsonSerializer.Serialize(Config(), Json.Default.ConnectConfig), DispatcherQueue, OnEvent);
        ResizeSession();
        var hr = session.Attach(panel.NativePointer);
        if (hr < 0) Native.Log($"the picture has nowhere to go: {hr:X8}");
        session.Visible(visible);
    }

    void EndSession()
    {
        if (session == null) return;
        keyboard = false;
        held.Clear();
        panel.ResetCursors();
        session.Dispose();
        session = null;
        App.Store.SetActive(pc.Id, false);
    }

    ConnectConfig Config()
    {
        var prefs = App.Store.Prefs;
        var config = new ConnectConfig
        {
            Relay = App.Store.Relay,
            HostId = pc.HostId,
            Identity = App.Store.Identity,
            Name = App.Store.ComputerName,
            Os = App.OsName,
            PinnedHostKey = pc.PinnedKey,
            Display = pc.Display,
            MaxFps = MaxFps(),
            Codecs = prefs.PreferHevc && App.HevcSupported ? new List<string> { "Hevc", "H264" } : new List<string> { "H264" },
            Sound = pc.Sound,
            Clipboard = pc.Clipboard,
            MaxBitrateKbps = prefs.MaxBitrateKbps,
            Direct = prefs.AllowDirect,
        };
        if (pc.FitToWindow && FitSpec() is { } fit)
        {
            config.Resolution = [fit.W, fit.H];
            config.ScalePercent = fit.Scale;
            lastFit = (fit.W, fit.H, fit.Scale, config.MaxFps);
        }
        return config;
    }

    void OnEvent(uint kind, string json)
    {
        switch (kind)
        {
            case Native.EvStatus:
                if (Parse(json, Json.Default.StatusEvent) is { } status) OnStatus(status);
                break;
            case Native.EvConnected:
                if (Parse(json, Json.Default.ConnectedEvent) is { } connected) OnConnected(connected);
                break;
            case Native.EvHostInfo:
                host = Parse(json, Json.Default.HostInfo) ?? host;
                CheckSignIn();
                break;
            case Native.EvStats:
                stats = Parse(json, Json.Default.StatsEvent) ?? stats;
                break;
            case Native.EvPath:
                path = Parse(json, Json.Default.PathEvent)?.Path ?? path;
                break;
            case Native.EvDisconnected:
                OnEnded(Parse(json, Json.Default.DisconnectedEvent) ?? new DisconnectedEvent());
                break;
            case Native.EvPicture:
                OnPicture();
                break;
            case Native.EvCursor:
                if (Parse(json, Json.Default.CursorEvent) is { } cursor) panel.SetCursor((nint)cursor.Cursor);
                break;
        }
    }

    static T? Parse<T>(string json, JsonTypeInfo<T> info) where T : class
    {
        try
        {
            return JsonSerializer.Deserialize(json, info);
        }
        catch (JsonException)
        {
            return null;
        }
    }

    void OnStatus(StatusEvent e)
    {
        if (e.Stage == "need_password")
        {
            ShowPassword(e.Wrong);
            if (TestHook.Active) TestHook.PasswordShown(this, e.Wrong);
            return;
        }
        if (phase == Phase.Reconnecting) return;
        var text = e.Stage switch
        {
            "reaching" => "Reaching the PC…",
            "securing" => "Securing the connection…",
            "pairing" => "Pairing with the PC…",
            _ => null,
        };
        if (text != null) ShowPhase(Phase.Connecting, text);
    }

    void OnConnected(ConnectedEvent e)
    {
        connectedOnce = true;
        App.Store.Update(pc.Id, p =>
        {
            p.PinnedKey = e.HostKey;
            p.HostName = e.Host.Name;
            p.LastConnected = DateTimeOffset.Now;
        });
        pc = App.Store.Get(pc.Id) ?? pc;
        App.Store.SetActive(pc.Id, true);
        ShowName();
        host = e.Host;
        autoSignInUntil = DateTime.UtcNow.AddSeconds(10);
        CheckSignIn();
        if (phase != Phase.Reconnecting) ShowPhase(Phase.Connecting, "Starting the session…");
        // PCs before 1.0.3 only fit when asked after connecting.
        if (Version.TryParse(e.Host.Version, out var v) && v < new Version(1, 0, 3)) Fit(0.3, force: true);
    }

    void OnPicture()
    {
        if (hasPicture) return;
        hasPicture = true;
        attempt = 0;
        ShowPhase(Phase.Connected);
    }

    void OnEnded(DisconnectedEvent e)
    {
        EndSession();
        hasPicture = false;
        if (closing || e.Code == "cancelled") return;
        if (connectedOnce && e.Code is "lost" or "timeout" or "relay_unreachable" or "offline" && pc.Reconnect && attempt < MaxAttempts)
        {
            attempt++;
            ShowPhase(Phase.Reconnecting, "Connection to the remote PC was lost", $"Trying to connect again ({attempt} of {MaxAttempts})");
            retryTimer.Interval = TimeSpan.FromSeconds(attempt == 1 ? 0.3 : Math.Min(attempt, 5));
            retryTimer.Start();
            return;
        }
        failure = e;
        ShowPhase(Phase.Failed, ErrorTitle(e.Code), ErrorDetail(e));
    }

    static string ErrorTitle(string code) => code switch
    {
        "offline" => "The PC is offline",
        "timeout" => "The PC didn't answer",
        "busy" => "The PC is busy",
        "wrong_password" or "too_many_attempts" => "Too many wrong passwords",
        "pairing_disabled" => "The PC isn't accepting new devices",
        "host_key_mismatch" => "This PC's identity changed",
        "incompatible" => "Glide versions don't match",
        "relay_unreachable" => "No internet connection",
        "closed" => "The session ended",
        "ended_at_pc" => "Someone at the PC ended the session",
        "no_relay" => "Choose a relay",
        _ => "The connection was lost",
    };

    static string ErrorDetail(DisconnectedEvent e) => e.Code switch
    {
        "offline" => "Make sure the PC is on, awake and connected to the internet, then try again.",
        "timeout" => "The PC was found but didn't respond. Try again in a moment.",
        "busy" => "Another session is starting on the PC. Try again in a moment.",
        "wrong_password" or "too_many_attempts" => "Wait a few minutes, then try again with the password set in Glide on the PC.",
        "pairing_disabled" => "Turn on “Allow new Macs to pair” in Glide on the PC, then try again.",
        "host_key_mismatch" => "If Glide was reinstalled on the PC, remove this PC and add it again.",
        "incompatible" => "Update Glide on the PC and on this computer.",
        "relay_unreachable" => "Check this computer's internet connection and try again.",
        "closed" => string.IsNullOrEmpty(e.Message) ? "The PC ended the session." : e.Message,
        "ended_at_pc" => "Ctrl was pressed three times on the PC's own keyboard.",
        "no_relay" => "Enter your relay's address in Settings.",
        _ => "Check the network on both computers and try again.",
    };

    // The overlay

    void ShowPhase(Phase p, string title = "", string detail = "")
    {
        phase = p;
        Overlay.Visibility = p == Phase.Connected ? Visibility.Collapsed : Visibility.Visible;
        Spinner.IsActive = p is Phase.Connecting or Phase.Reconnecting;
        Spinner.Visibility = Spinner.IsActive ? Visibility.Visible : Visibility.Collapsed;
        OverlayTitle.Text = title;
        OverlayDetail.Text = detail;
        OverlayDetail.Visibility = detail.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        PasswordInput.Visibility = Visibility.Collapsed;
        PasswordWrong.Visibility = Visibility.Collapsed;
        CloseButton.Content = p == Phase.Failed ? "Close" : "Cancel";
        MainButton.IsEnabled = true;
        MainButton.Visibility = p == Phase.Failed ? Visibility.Visible : Visibility.Collapsed;
        MainButton.Content = failure?.Code == "host_key_mismatch" ? "Connect Anyway" : "Reconnect";
        UpdateKeyboard();
    }

    void ShowPassword(bool wrong)
    {
        ShowPhase(Phase.Password, "Enter the PC's password", "It's set in Glide on the PC. You only need it the first time.");
        PasswordInput.Visibility = Visibility.Visible;
        PasswordInput.Password = "";
        // Always there, so the dialog doesn't jump when it appears.
        PasswordWrong.Visibility = Visibility.Visible;
        PasswordWrong.Opacity = wrong ? 1 : 0;
        MainButton.Visibility = Visibility.Visible;
        MainButton.Content = "Connect";
        MainButton.IsEnabled = false;
        PasswordInput.Focus(FocusState.Programmatic);
    }

    /// <summary>Types a password into the prompt and sends it (test runs).</summary>
    public void EnterPassword(string password)
    {
        PasswordInput.Password = password;
        SubmitPassword();
    }

    void SubmitPassword()
    {
        var password = PasswordInput.Password;
        if (password.Length == 0 || session == null) return;
        PasswordInput.Password = "";
        session.Password(password);
        ShowPhase(Phase.Connecting, "Pairing with the PC…");
    }

    void PasswordInput_PasswordChanged(object sender, RoutedEventArgs e) => MainButton.IsEnabled = PasswordInput.Password.Length > 0;

    void PasswordInput_KeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key != Windows.System.VirtualKey.Enter) return;
        SubmitPassword();
        e.Handled = true;
    }

    void CloseButton_Click(object sender, RoutedEventArgs e) => Close();

    void MainButton_Click(object sender, RoutedEventArgs e)
    {
        if (phase == Phase.Password)
        {
            SubmitPassword();
            return;
        }
        if (failure?.Code == "host_key_mismatch")
        {
            // Trusts the PC's new identity.
            App.Store.Update(pc.Id, p => p.PinnedKey = null);
            pc.PinnedKey = null;
        }
        failure = null;
        attempt = 0;
        ShowPhase(Phase.Connecting, "Connecting…");
        Connect();
    }

    // Keyboard

    /// <summary>
    /// The keyboard goes to the PC (Windows key, Alt+Tab and all) while the
    /// picture is up and this window is in front, but not while a menu or
    /// dialog here needs it.
    /// </summary>
    void UpdateKeyboard()
    {
        var want = session != null && hasPicture && phase == Phase.Connected && active && !menuOpen && !dialogOpen && !TestHook.SameMachine;
        if (want == keyboard) return;
        keyboard = want;
        session?.Keyboard(Hwnd, want);
    }

    void Window_Activated(object sender, WindowActivatedEventArgs args)
    {
        active = args.WindowActivationState != WindowActivationState.Deactivated;
        UpdateKeyboard();
    }

    // Mouse

    void Panel_Pointer(object sender, PointerRoutedEventArgs e)
    {
        if (session == null || !hasPicture) return;
        var point = e.GetCurrentPoint(panel);
        lastX = (float)(point.Position.X * panel.CompositionScaleX);
        lastY = (float)(point.Position.Y * panel.CompositionScaleY);
        if (ButtonOf(point.Properties.PointerUpdateKind) is { } change)
        {
            var (button, down) = change;
            if (pc.SwapMouseButtons && button < 2) button ^= 1;
            if (down)
            {
                held.Add(button);
                panel.CapturePointer(e.Pointer);
            }
            else
            {
                held.Remove(button);
            }
            session.Pointer(down ? 1u : 2u, button, lastX, lastY);
            if (held.Count == 0) panel.ReleasePointerCapture(e.Pointer);
        }
        else
        {
            session.Pointer(0, 0, lastX, lastY);
        }
        // The connection bar comes down when the pointer reaches the top of the screen.
        if (FullScreen && PinButton.IsChecked != true && point.Position.Y < 2) ShowBar(true);
        e.Handled = true;
    }

    /// <summary>A button going down or up, numbered as glide_mouse_button's.</summary>
    static (byte Button, bool Down)? ButtonOf(PointerUpdateKind kind) => kind switch
    {
        PointerUpdateKind.LeftButtonPressed => (0, true),
        PointerUpdateKind.LeftButtonReleased => (0, false),
        PointerUpdateKind.RightButtonPressed => (1, true),
        PointerUpdateKind.RightButtonReleased => (1, false),
        PointerUpdateKind.MiddleButtonPressed => (2, true),
        PointerUpdateKind.MiddleButtonReleased => (2, false),
        PointerUpdateKind.XButton1Pressed => (3, true),
        PointerUpdateKind.XButton1Released => (3, false),
        PointerUpdateKind.XButton2Pressed => (4, true),
        PointerUpdateKind.XButton2Released => (4, false),
        _ => null,
    };

    /// <summary>Wheel deltas go as they are: 120 a notch, finer from touchpads.</summary>
    void Panel_Wheel(object sender, PointerRoutedEventArgs e)
    {
        if (session == null || !hasPicture) return;
        var props = e.GetCurrentPoint(panel).Properties;
        var delta = (short)Math.Clamp(props.MouseWheelDelta, short.MinValue, short.MaxValue);
        if (props.IsHorizontalMouseWheel) session.Wheel(delta, 0);
        else session.Wheel(0, delta);
        e.Handled = true;
    }

    /// <summary>Buttons still down on the PC come up when this window loses the mouse.</summary>
    void Panel_CaptureLost(object sender, PointerRoutedEventArgs e)
    {
        if (session != null)
        {
            foreach (var b in held) session.Pointer(2, b, lastX, lastY);
        }
        held.Clear();
    }

    // Size

    void PanelResized()
    {
        if (panel.ActualWidth < 1 || panel.ActualHeight < 1) return;
        if (!started)
        {
            started = true;
            if (panel.XamlRoot is { } root)
            {
                root.Changed += (_, _) =>
                {
                    UpdateCaptionSpace();
                    Fit(0.2);
                };
            }
            UpdateCaptionSpace();
            Connect();
            return;
        }
        ResizeSession();
        // The PC follows once the window settles.
        Fit(0.3);
    }

    void ResizeSession()
    {
        var w = (uint)Math.Max(1, Math.Round(panel.ActualWidth * panel.CompositionScaleX));
        var h = (uint)Math.Max(1, Math.Round(panel.ActualHeight * panel.CompositionScaleY));
        session?.Resize(w, h, panel.CompositionScaleX, panel.CompositionScaleY);
    }

    void UpdateCaptionSpace()
    {
        if (panel.XamlRoot is { } root) CaptionSpace.Width = new GridLength(AppWindow.TitleBar.RightInset / root.RasterizationScale);
    }

    uint MaxFps() => Math.Clamp(Native.gn_refresh_rate(Hwnd), 30u, 120u);

    /// <summary>
    /// The desktop size and Windows scale that fill the panel pixel for pixel, as
    /// the Mac app's fitSpec: at most 3840 × 2400 (the hardware encoders' limit),
    /// at least 640 × 480, even sizes, and 100 % under a low bandwidth limit.
    /// </summary>
    (uint W, uint H, uint Scale)? FitSpec()
    {
        double w = panel.ActualWidth, h = panel.ActualHeight;
        if (w < 1 || h < 1 || panel.XamlRoot is not { } root) return null;
        var cap = App.Store.Prefs.MaxBitrateKbps;
        var scale = cap > 0 && cap <= 10_000 ? 1.0 : Math.Max(1.0, root.RasterizationScale);
        double pw = w * scale, ph = h * scale;
        var shrink = Math.Min(1.0, Math.Min(3840 / pw, 2400 / ph));
        pw *= shrink;
        ph *= shrink;
        scale *= shrink;
        var grow = Math.Max(1.0, Math.Max(640 / pw, 480 / ph));
        // Rounded up to even: an odd pixel is cropped rather than left black.
        static uint Even(double v) => (uint)(((int)Math.Round(v, MidpointRounding.AwayFromZero) + 1) / 2 * 2);
        return (Even(pw * grow), Even(ph * grow), (uint)Math.Max(100, Math.Round(scale * 100, MidpointRounding.AwayFromZero)));
    }

    void Fit(double seconds, bool force = false)
    {
        fitForce |= force;
        fitTimer.Stop();
        fitTimer.Interval = TimeSpan.FromSeconds(Math.Max(0.001, seconds));
        fitTimer.Start();
    }

    /// <summary>Asks the PC for the size, scale and refresh rate that fill this window.</summary>
    void SendFit()
    {
        var force = fitForce;
        fitForce = false;
        if (session == null || !connectedOnce) return;
        var fps = MaxFps();
        if (pc.FitToWindow)
        {
            if (FitSpec() is not { } fit) return;
            (uint, uint, uint, uint) spec = (fit.W, fit.H, fit.Scale, fps);
            if (!force && lastFit == spec) return;
            lastFit = spec;
            session.Command($"{{\"configure_stream\":{{\"resolution\":[{fit.W},{fit.H}],\"scale_percent\":{fit.Scale},\"max_fps\":{fps},\"full_range\":true}}}}");
        }
        else
        {
            (uint, uint, uint, uint) spec = (0, 0, 0, fps);
            if (!force && lastFit == spec) return;
            lastFit = spec;
            session.Command($"{{\"configure_stream\":{{\"scale_percent\":0,\"max_fps\":{fps},\"full_range\":true}}}}");
        }
    }

    /// <summary>"Fit PC to Window": the PC follows the window, or gets its own resolution back.</summary>
    void ToggleFit()
    {
        var fit = !pc.FitToWindow;
        App.Store.Update(pc.Id, p => p.FitToWindow = fit);
        pc.FitToWindow = fit;
        lastFit = null;
        if (fit) Fit(0, force: true);
        else if (host != null) session?.Command($"{{\"restore_resolution\":{host.ActiveDisplay}}}");
    }

    void SetVisible(bool v)
    {
        if (v == visible) return;
        visible = v;
        session?.Visible(v);
    }

    void AppWindow_Changed(AppWindow sender, AppWindowChangedEventArgs args)
    {
        if (args.DidPresenterChange) ApplyPresenter();
        SetVisible(sender.IsVisible && !Native.IsIconic(Hwnd));
    }

    // Full screen

    bool FullScreen => AppWindow.Presenter.Kind == AppWindowPresenterKind.FullScreen;

    public void ToggleFullScreen() =>
        AppWindow.SetPresenter(FullScreen ? AppWindowPresenterKind.Overlapped : AppWindowPresenterKind.FullScreen);

    void ApplyPresenter()
    {
        var full = FullScreen;
        TitleRow.Height = new GridLength(full ? 0 : 32);
        AppTitleBar.Visibility = full ? Visibility.Collapsed : Visibility.Visible;
        ShowBar(PinButton.IsChecked == true);
        Fit(0.1);
    }

    void ShowBar(bool show)
    {
        ConnectionBar.Visibility = show && FullScreen ? Visibility.Visible : Visibility.Collapsed;
        if (show && PinButton.IsChecked != true) barTimer.Start();
    }

    void FullScreen_Click(object sender, RoutedEventArgs e) => ToggleFullScreen();

    void Pin_Click(object sender, RoutedEventArgs e)
    {
        if (PinButton.IsChecked != true) barTimer.Start();
    }

    void ConnectionBar_PointerEntered(object sender, PointerRoutedEventArgs e)
    {
        overBar = true;
        barTimer.Stop();
    }

    void ConnectionBar_PointerExited(object sender, PointerRoutedEventArgs e)
    {
        overBar = false;
        if (PinButton.IsChecked != true) barTimer.Start();
    }

    void Minimize_Click(object sender, RoutedEventArgs e) => Native.ShowWindow(Hwnd, Native.SwMinimize);

    void Disconnect_Click(object sender, RoutedEventArgs e) => Close();

    // The session menu

    void More_Click(object sender, RoutedEventArgs e)
    {
        var menu = SessionMenu();
        menu.Opened += (_, _) =>
        {
            menuOpen = true;
            UpdateKeyboard();
        };
        menu.Closed += (_, _) =>
        {
            menuOpen = false;
            UpdateKeyboard();
            if (PinButton.IsChecked != true && !overBar) barTimer.Start();
        };
        menu.ShowAt((FrameworkElement)sender);
    }

    MenuFlyout SessionMenu()
    {
        var menu = new MenuFlyout();
        var live = session != null && hasPicture;
        Item(menu, "Send Ctrl+Alt+Del", live, () => session?.Command("{\"sas\":true}"));
        if (host?.Os.StartsWith("Windows", StringComparison.OrdinalIgnoreCase) == true) Item(menu, "Unlock PC", live, UnlockPc);
        if (host is { Displays.Count: > 1 } h)
        {
            var displays = new MenuFlyoutSubItem { Text = "Display", IsEnabled = live };
            for (var i = 0; i < h.Displays.Count; i++)
            {
                var d = h.Displays[i];
                var item = new RadioMenuFlyoutItem
                {
                    Text = $"Display {i + 1} ({d.Width} × {d.Height})",
                    GroupName = "Display",
                    IsChecked = d.Id == h.ActiveDisplay,
                };
                var id = d.Id;
                item.Click += (_, _) => session?.Command($"{{\"select_display\":{id}}}");
                displays.Items.Add(item);
            }
            menu.Items.Add(displays);
        }
        var fit = new ToggleMenuFlyoutItem { Text = "Fit PC to Window", IsChecked = pc.FitToWindow, IsEnabled = live };
        fit.Click += (_, _) => ToggleFit();
        menu.Items.Add(fit);
        Item(menu, "Refresh Screen", live, () => session?.Command("{\"keyframe\":true}"));
        menu.Items.Add(new MenuFlyoutSeparator());
        Item(menu, "Show Connection Information", true, () => _ = ShowInfoAsync());
        menu.Items.Add(new MenuFlyoutSeparator());
        Item(menu, "Disconnect", true, Close);
        return menu;
    }

    // Windows sign-in

    /// <summary>Until when a locked PC is signed in to by itself: just after connecting.</summary>
    DateTime autoSignInUntil = DateTime.MinValue;
    /// <summary>This window asked for the Windows sign-in once already.</summary>
    bool askedSignIn;

    /// <summary>Signs in to Windows on connecting: with the saved PIN or password, or by asking for it once.</summary>
    void CheckSignIn()
    {
        if (host is not { NeedsSignIn: true } h || DateTime.UtcNow >= autoSignInUntil) return;
        autoSignInUntil = DateTime.MinValue;
        if (Store.UnlockSecret(pc.Id) is { } secret)
        {
            SendUnlock(secret);
        }
        else if (!askedSignIn)
        {
            askedSignIn = true;
            _ = AskSignInAsync(h.Desktop == "SignedOut");
        }
    }

    void UnlockPc()
    {
        if (Store.UnlockSecret(pc.Id) is { } secret) SendUnlock(secret);
        else _ = AskSignInAsync(false);
    }

    void SendUnlock(string secret) => session?.Command($"{{\"unlock\":\"{JsonEncodedText.Encode(secret)}\"}}");

    async Task AskSignInAsync(bool signedOut)
    {
        if (dialogOpen || Content.XamlRoot == null) return;
        var box = new PasswordBox { PlaceholderText = "PIN or password" };
        var remember = new CheckBox { Content = "Remember on this computer", IsChecked = true };
        var body = new StackPanel { Spacing = 12, Width = 320 };
        body.Children.Add(new TextBlock { Text = "Enter the PIN or password you use to sign in to Windows.", TextWrapping = TextWrapping.Wrap });
        body.Children.Add(box);
        body.Children.Add(remember);
        var dialog = new ContentDialog
        {
            Title = signedOut ? $"Sign in to {pc.DisplayName}" : $"Unlock {pc.DisplayName}",
            Content = body,
            PrimaryButtonText = signedOut ? "Sign In" : "Unlock",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Primary,
            XamlRoot = Content.XamlRoot,
            Style = (Style)Application.Current.Resources["DefaultContentDialogStyle"],
        };
        dialogOpen = true;
        UpdateKeyboard();
        try
        {
            if (await dialog.ShowAsync() == ContentDialogResult.Primary && box.Password.Length > 0)
            {
                if (remember.IsChecked == true) Store.SetUnlockSecret(pc.Id, box.Password);
                SendUnlock(box.Password);
            }
        }
        finally
        {
            dialogOpen = false;
            UpdateKeyboard();
        }
    }

    static void Item(MenuFlyout menu, string text, bool enabled, Action action)
    {
        var item = new MenuFlyoutItem { Text = text, IsEnabled = enabled };
        item.Click += (_, _) => action();
        menu.Items.Add(item);
    }

    // Connection Information

    ContentDialog? infoDialog;

    public void ShowInfo() => _ = ShowInfoAsync();

    public void HideInfo() => infoDialog?.Hide();

    async Task ShowInfoAsync()
    {
        if (dialogOpen) return;
        (string Label, Func<string> Value)[] rows =
        [
            ("Remote PC", () => pc.DisplayName),
            ("Transport Protocol", () => hasPicture ? Transport(stats?.Path ?? path) : "Not connected"),
            ("Round-Trip Time (RTT)", () => Ms(stats?.RttMs)),
            ("Latency", () => Ms(Latency())),
            ("Bandwidth", () => hasPicture && stats != null ? Mbps(stats.Kbps) : "–"),
            ("Resolution", () => stats?.Host is { Width: > 0 } hs ? $"{hs.Width} × {hs.Height}" : "–"),
            ("Frame Rate", () => hasPicture && stats != null ? $"{Math.Round(stats.Fps)} fps" : "–"),
            ("Encoder", () => stats?.Host?.Encoder is { Length: > 0 } encoder ? encoder : "–"),
            ("Decoder", () => Rendering()?.Decoder is { Length: > 0 } decoder ? decoder : "–"),
        ];
        var secondary = (Brush)Application.Current.Resources["TextFillColorSecondaryBrush"];
        var grid = new Grid { ColumnSpacing = 24, RowSpacing = 8 };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        var values = new List<(TextBlock Text, Func<string> Value)>();
        for (var i = 0; i < rows.Length; i++)
        {
            grid.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
            var label = new TextBlock { Text = rows[i].Label };
            var value = new TextBlock { Foreground = secondary, IsTextSelectionEnabled = true, TextWrapping = TextWrapping.Wrap };
            Grid.SetRow(label, i);
            Grid.SetRow(value, i);
            Grid.SetColumn(value, 1);
            grid.Children.Add(label);
            grid.Children.Add(value);
            values.Add((value, rows[i].Value));
        }
        var body = new StackPanel { MinWidth = 400, Spacing = 16 };
        body.Children.Add(grid);
        body.Children.Add(new TextBlock
        {
            Text = "Details refresh automatically every second.",
            Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
            Foreground = secondary,
        });

        void Refresh()
        {
            foreach (var (text, value) in values) text.Text = value();
        }

        Refresh();
        var timer = DispatcherQueue.CreateTimer();
        timer.Interval = TimeSpan.FromSeconds(1);
        timer.Tick += (_, _) => Refresh();
        timer.Start();
        infoDialog = new ContentDialog
        {
            Title = "Connection Information",
            Content = body,
            CloseButtonText = "Close",
            DefaultButton = ContentDialogButton.Close,
            XamlRoot = Content.XamlRoot,
            Style = (Style)Application.Current.Resources["DefaultContentDialogStyle"],
        };
        dialogOpen = true;
        UpdateKeyboard();
        try
        {
            await infoDialog.ShowAsync();
        }
        finally
        {
            timer.Stop();
            infoDialog = null;
            dialogOpen = false;
            UpdateKeyboard();
        }
    }

    /// <summary>As Windows App's Connection Information names the transport.</summary>
    static string Transport(string path) => path.ToLowerInvariant() switch
    {
        "lan" or "directlan" => "UDP (Local Direct)",
        "direct" or "internet" => "UDP",
        _ => "WebSocket (Relay)",
    };

    string Ms(double? v) => hasPicture && v is > 0 ? $"{Math.Round(v.Value)} ms" : "–";

    static string Mbps(double kbps) => kbps >= 1000 ? $"{kbps / 1000:0.0} Mbps" : $"{Math.Round(kbps)} kbps";

    /// <summary>Capture to arrival (from the client), plus decoding and presenting here.</summary>
    double? Latency() => stats == null ? null : stats.LatencyMs + (Rendering() is { } r ? r.DecodeMs + r.PresentMs : 0);

    /// <summary>What this computer does with the picture: decoder, decode and present times.</summary>
    internal RenderStats? Rendering() => session?.Stats() is { } json ? Parse(json, Json.Default.RenderStats) : null;

    /// <summary>Input to picture (test runs). Blocks: call it off the UI thread.</summary>
    internal ProbeResult? Probe(uint presses, ushort key, ushort undo) =>
        session?.Probe(presses, key, undo) is { } json ? Parse(json, Json.Default.ProbeResult) : null;

    void Window_Closed(object sender, WindowEventArgs args)
    {
        closing = true;
        retryTimer.Stop();
        fitTimer.Stop();
        barTimer.Stop();
        EndSession();
    }
}
