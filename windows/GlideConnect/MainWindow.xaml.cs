using Microsoft.UI;
using Microsoft.UI.Text;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Windows.ApplicationModel.DataTransfer;
using Windows.Graphics;

namespace GlideConnect;

/// <summary>The saved PCs as tiles, as Windows App shows devices; and Settings.</summary>
public sealed partial class MainWindow : Window
{
    readonly Dictionary<string, (Ellipse Dot, TextBlock Status)> tiles = [];
    bool favorites, loading, dialogOpen;

    public nint Hwnd { get; }

    public MainWindow()
    {
        InitializeComponent();
        Hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
        Title = "Glide Connect";
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(AppTitleBar);
        AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;
        AppWindow.SetIcon(System.IO.Path.Combine(AppContext.BaseDirectory, "Assets", "Glide.ico"));
        Place(1120, 740);
        foreach (var (title, _) in Choices.Bandwidth) Bandwidth.Items.Add(title);

        App.Store.Changed += Reload;
        App.Store.StatusChanged += UpdateStatuses;
        Closed += (_, _) =>
        {
            App.Store.Changed -= Reload;
            App.Store.StatusChanged -= UpdateStatuses;
        };
        Nav.SelectedItem = DevicesItem;
        Reload();
    }

    /// <summary>Centred on its screen, at most the screen's size.</summary>
    void Place(int width, int height)
    {
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        var scale = Native.GetDpiForWindow(Hwnd) / 96.0;
        int w = Math.Min((int)(width * scale), area.Width), h = Math.Min((int)(height * scale), area.Height);
        AppWindow.MoveAndResize(new RectInt32(area.X + (area.Width - w) / 2, area.Y + (area.Height - h) / 2, w, h));
    }

    public void ShowDevices() => Nav.SelectedItem = DevicesItem;

    public void ShowSettings() => Nav.SelectedItem = Nav.SettingsItem;

    void Nav_SelectionChanged(NavigationView sender, NavigationViewSelectionChangedEventArgs args)
    {
        var settings = args.IsSettingsSelected;
        favorites = !settings && (args.SelectedItemContainer?.Tag as string) == "favorites";
        DevicesView.Visibility = settings ? Visibility.Collapsed : Visibility.Visible;
        SettingsView.Visibility = settings ? Visibility.Visible : Visibility.Collapsed;
        if (settings) LoadSettings();
        else Reload();
    }

    // Devices

    void Reload()
    {
        PageTitle.Text = favorites ? "Favorites" : "Devices";
        SortByName.IsChecked = !App.Store.Prefs.SortByRecent;
        SortByRecent.IsChecked = App.Store.Prefs.SortByRecent;
        tiles.Clear();
        Tiles.Items.Clear();
        var list = Shown();
        foreach (var pc in list) Tiles.Items.Add(Tile(pc));
        var empty = list.Count == 0;
        Tiles.Visibility = empty ? Visibility.Collapsed : Visibility.Visible;
        EmptyState.Visibility = empty ? Visibility.Visible : Visibility.Collapsed;
        if (empty) ShowEmpty();
        UpdateStatuses();
    }

    /// <summary>The PCs on the page: Favorites or all, matching the search, sorted.</summary>
    List<Pc> Shown()
    {
        IEnumerable<Pc> list = App.Store.Pcs;
        if (favorites) list = list.Where(p => p.Favorite);
        var q = Search.Text.Trim();
        if (q.Length > 0)
        {
            var digits = Pc.Digits(q);
            list = list.Where(p =>
                p.DisplayName.Contains(q, StringComparison.OrdinalIgnoreCase)
                || (p.HostName ?? "").Contains(q, StringComparison.OrdinalIgnoreCase)
                || (digits.Length > 0 && p.HostId.Contains(digits, StringComparison.Ordinal)));
        }
        var byName = StringComparer.OrdinalIgnoreCase;
        return App.Store.Prefs.SortByRecent
            ? list.OrderByDescending(p => p.LastConnected ?? DateTimeOffset.MinValue).ThenBy(p => p.DisplayName, byName).ToList()
            : list.OrderBy(p => p.DisplayName, byName).ToList();
    }

    void ShowEmpty()
    {
        var q = Search.Text.Trim();
        EmptyIcon.Visibility = Visibility.Visible;
        EmptyAdd.Visibility = Visibility.Collapsed;
        if (q.Length > 0)
        {
            EmptyIcon.Visibility = Visibility.Collapsed;
            EmptyTitle.Text = $"No Results for “{q}”";
            EmptyDetail.Text = "Check the spelling or try a new search.";
        }
        else if (favorites && App.Store.Pcs.Count > 0)
        {
            EmptyIcon.Glyph = "";
            EmptyTitle.Text = "No Favorites";
            EmptyDetail.Text = "PCs that you pin to Favorites will appear here.";
        }
        else
        {
            EmptyIcon.Glyph = "";
            EmptyTitle.Text = "No Devices";
            EmptyDetail.Text = "Add a PC with the 9-digit ID that Glide shows on it.";
            EmptyAdd.Visibility = Visibility.Visible;
        }
    }

    /// <summary>A PC as a tile: its name and state over Glide's backdrop, "…" for its actions.</summary>
    GridViewItem Tile(Pc pc)
    {
        var white = new SolidColorBrush(Colors.White);
        var tile = new Grid
        {
            Width = 248,
            Height = 155,
            CornerRadius = new CornerRadius(8),
            Tag = pc.Id,
            Background = new LinearGradientBrush
            {
                StartPoint = new Windows.Foundation.Point(0, 0),
                EndPoint = new Windows.Foundation.Point(1, 1),
                GradientStops =
                {
                    new GradientStop { Color = ColorHelper.FromArgb(255, 115, 140, 181), Offset = 0 },
                    new GradientStop { Color = ColorHelper.FromArgb(255, 51, 66, 112), Offset = 1 },
                },
            },
        };
        tile.Children.Add(new FontIcon
        {
            Glyph = "",
            FontSize = 40,
            Foreground = new SolidColorBrush(ColorHelper.FromArgb(102, 255, 255, 255)),
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(0, 0, 0, 28),
        });
        // Keeps the name readable over any backdrop.
        tile.Children.Add(new Border
        {
            Height = 80,
            VerticalAlignment = VerticalAlignment.Bottom,
            CornerRadius = new CornerRadius(0, 0, 8, 8),
            Background = new LinearGradientBrush
            {
                StartPoint = new Windows.Foundation.Point(0, 0),
                EndPoint = new Windows.Foundation.Point(0, 1),
                GradientStops =
                {
                    new GradientStop { Color = ColorHelper.FromArgb(0, 0, 0, 0), Offset = 0 },
                    new GradientStop { Color = ColorHelper.FromArgb(153, 0, 0, 0), Offset = 1 },
                },
            },
        });

        var dot = new Ellipse { Width = 7, Height = 7, VerticalAlignment = VerticalAlignment.Center, Visibility = Visibility.Collapsed };
        var status = new TextBlock
        {
            FontSize = 12,
            Foreground = new SolidColorBrush(ColorHelper.FromArgb(217, 255, 255, 255)),
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        var line = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6 };
        line.Children.Add(dot);
        line.Children.Add(status);
        var text = new StackPanel { Margin = new Thickness(12, 0, 12, 10), VerticalAlignment = VerticalAlignment.Bottom, Spacing = 2 };
        text.Children.Add(new TextBlock
        {
            Text = pc.DisplayName,
            Foreground = white,
            FontWeight = FontWeights.SemiBold,
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        text.Children.Add(line);
        tile.Children.Add(text);

        var menu = Menu(pc);
        var more = new Button
        {
            Content = new FontIcon { Glyph = "", FontSize = 14 },
            Width = 32,
            Height = 32,
            Padding = new Thickness(0),
            Margin = new Thickness(8),
            CornerRadius = new CornerRadius(16),
            HorizontalAlignment = HorizontalAlignment.Right,
            VerticalAlignment = VerticalAlignment.Top,
            Background = new SolidColorBrush(ColorHelper.FromArgb(89, 0, 0, 0)),
            Foreground = white,
            BorderThickness = new Thickness(0),
            Opacity = 0,
            Flyout = menu,
        };
        ToolTipService.SetToolTip(more, "More options");
        AutomationProperties.SetName(more, "More options");
        tile.Children.Add(more);

        var item = new GridViewItem { Content = tile, Tag = pc.Id, ContextFlyout = menu };
        AutomationProperties.SetName(item, pc.DisplayName);
        item.PointerEntered += (_, _) => more.Opacity = 1;
        item.PointerExited += (_, _) => more.Opacity = item.FocusState == FocusState.Unfocused ? 0 : 1;
        item.GotFocus += (_, _) => more.Opacity = 1;
        item.LostFocus += (_, _) => more.Opacity = 0;
        tiles[pc.Id] = (dot, status);
        return item;
    }

    void UpdateStatuses()
    {
        foreach (var pc in App.Store.Pcs)
        {
            if (!tiles.TryGetValue(pc.Id, out var t)) continue;
            Windows.UI.Color? dot = null;
            string text;
            if (App.Store.Active.Contains(pc.Id))
            {
                text = "Connected";
                dot = Application.Current.Resources.TryGetValue("SystemAccentColorLight2", out var accent) && accent is Windows.UI.Color c
                    ? c
                    : ColorHelper.FromArgb(255, 96, 205, 255);
            }
            else if (App.Store.Online.TryGetValue(pc.HostId, out var online))
            {
                text = online ? "Ready to connect" : "Offline";
                if (online) dot = ColorHelper.FromArgb(255, 108, 203, 95);
            }
            else
            {
                text = LastConnected(pc.LastConnected);
            }
            t.Status.Text = text;
            t.Dot.Visibility = dot == null ? Visibility.Collapsed : Visibility.Visible;
            if (dot is { } color) t.Dot.Fill = new SolidColorBrush(color);
        }
    }

    /// <summary>As Windows App words it under a PC's name.</summary>
    static string LastConnected(DateTimeOffset? at)
    {
        if (at is not { } t) return "Never connected";
        var ago = DateTimeOffset.Now - t;
        var when =
            ago < TimeSpan.FromMinutes(1) ? "just now"
            : ago < TimeSpan.FromHours(1) ? $"{Count((int)ago.TotalMinutes, "minute")} ago"
            : ago < TimeSpan.FromDays(1) ? $"{Count((int)ago.TotalHours, "hour")} ago"
            : ago < TimeSpan.FromDays(2) ? "yesterday"
            : ago < TimeSpan.FromDays(7) ? $"{Count((int)ago.TotalDays, "day")} ago"
            : ago < TimeSpan.FromDays(30) ? $"{Count((int)(ago.TotalDays / 7), "week")} ago"
            : ago < TimeSpan.FromDays(365) ? $"{Count((int)(ago.TotalDays / 30), "month")} ago"
            : $"{Count((int)(ago.TotalDays / 365), "year")} ago";
        return $"Last connected {when}";
    }

    static string Count(int n, string unit) => n == 1 ? $"1 {unit}" : $"{n} {unit}s";

    /// <summary>The same actions behind right-click and the tile's "…".</summary>
    MenuFlyout Menu(Pc pc)
    {
        var menu = new MenuFlyout();
        Item(menu, "Connect", () => App.Connect(pc.Id));
        Item(menu, "Edit…", () => OpenPcDialog(App.Store.Get(pc.Id)));
        menu.Items.Add(new MenuFlyoutSeparator());
        Item(menu, pc.Favorite ? "Unpin from Favorites" : "Pin to Favorites", () => App.Store.Update(pc.Id, p => p.Favorite = !p.Favorite));
        Item(menu, "Duplicate", () => Duplicate(pc.Id));
        Item(menu, "Copy ID", () => Copy(pc.HostId));
        menu.Items.Add(new MenuFlyoutSeparator());
        Item(menu, "Delete…", () => _ = DeleteAsync(pc.Id));
        return menu;
    }

    static void Item(MenuFlyout menu, string text, Action action)
    {
        var item = new MenuFlyoutItem { Text = text };
        item.Click += (_, _) => action();
        menu.Items.Add(item);
    }

    /// <summary>Another entry for the same PC, for a second set of settings.</summary>
    static void Duplicate(string id)
    {
        if (App.Store.Get(id) is not { } pc) return;
        var copy = pc.Copy();
        copy.Id = Guid.NewGuid().ToString("N");
        copy.FriendlyName = $"{pc.DisplayName} copy";
        copy.Favorite = false;
        copy.LastConnected = null;
        copy.Display = null;
        App.Store.Upsert(copy);
    }

    static void Copy(string text)
    {
        var data = new DataPackage();
        data.SetText(text);
        Clipboard.SetContent(data);
    }

    /// <summary>Add PC (pc null) or Edit PC. Null if a dialog is already open.</summary>
    public PcDialog? OpenPcDialog(Pc? pc)
    {
        if (dialogOpen) return null;
        dialogOpen = true;
        var dialog = new PcDialog(pc) { XamlRoot = Content.XamlRoot };
        _ = ShowPcDialogAsync(dialog);
        return dialog;
    }

    async Task ShowPcDialogAsync(PcDialog dialog)
    {
        try
        {
            if (await dialog.ShowAsync() == ContentDialogResult.Primary) dialog.Save();
        }
        finally
        {
            dialogOpen = false;
        }
    }

    async Task DeleteAsync(string id)
    {
        if (dialogOpen || App.Store.Get(id) is not { } pc) return;
        dialogOpen = true;
        try
        {
            var dialog = new ContentDialog
            {
                Title = $"Delete “{pc.DisplayName}”?",
                Content = "Its settings are removed from this computer. You can add it again with its ID.",
                PrimaryButtonText = "Delete",
                CloseButtonText = "Cancel",
                DefaultButton = ContentDialogButton.Close,
                XamlRoot = Content.XamlRoot,
                Style = (Style)Application.Current.Resources["DefaultContentDialogStyle"],
            };
            if (await dialog.ShowAsync() == ContentDialogResult.Primary) App.Store.Remove(id);
        }
        finally
        {
            dialogOpen = false;
        }
    }

    void Search_TextChanged(AutoSuggestBox sender, AutoSuggestBoxTextChangedEventArgs args) => Reload();

    void AddPc_Click(object sender, RoutedEventArgs e) => OpenPcDialog(null);

    void Refresh_Click(object sender, RoutedEventArgs e) => StatusPoller.Refresh();

    void Sort_Click(object sender, RoutedEventArgs e)
    {
        App.Store.Prefs.SortByRecent = SortByRecent.IsChecked;
        App.Store.SavePrefs();
        Reload();
    }

    void Tiles_ItemClick(object sender, ItemClickEventArgs e)
    {
        if ((e.ClickedItem as FrameworkElement)?.Tag is string id) App.Connect(id);
    }

    // Settings

    void LoadSettings()
    {
        loading = true;
        var p = App.Store.Prefs;
        ComputerName.Text = p.ComputerName ?? "";
        ComputerName.PlaceholderText = Store.DefaultComputerName;
        AutoUpdate.IsOn = p.AutoUpdate;
        VersionText.Text = $"Version {Native.Version}";
        PreferHevc.IsEnabled = App.HevcSupported;
        PreferHevc.IsOn = p.PreferHevc && App.HevcSupported;
        Bandwidth.SelectedIndex = Math.Max(0, Array.FindIndex(Choices.Bandwidth, c => c.Kbps == p.MaxBitrateKbps));
        AllowDirect.IsOn = p.AllowDirect;
        RelayBox.Text = p.Relay ?? "";
        RelayBox.PlaceholderText = Native.DefaultRelay.Contains("relay.invalid") ? "https://glide-relay.example.workers.dev" : Native.DefaultRelay;
        loading = false;
    }

    void Save(Action<Prefs> change)
    {
        if (loading) return;
        change(App.Store.Prefs);
        App.Store.SavePrefs();
    }

    void ComputerName_TextChanged(object sender, TextChangedEventArgs e) =>
        Save(p => p.ComputerName = string.IsNullOrWhiteSpace(ComputerName.Text) ? null : ComputerName.Text.Trim());

    void AutoUpdate_Toggled(object sender, RoutedEventArgs e) => Save(p => p.AutoUpdate = AutoUpdate.IsOn);

    void PreferHevc_Toggled(object sender, RoutedEventArgs e) => Save(p => p.PreferHevc = PreferHevc.IsOn);

    void AllowDirect_Toggled(object sender, RoutedEventArgs e) => Save(p => p.AllowDirect = AllowDirect.IsOn);

    void Bandwidth_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (Bandwidth.SelectedIndex >= 0) Save(p => p.MaxBitrateKbps = Choices.Bandwidth[Bandwidth.SelectedIndex].Kbps);
    }

    void RelayBox_TextChanged(object sender, TextChangedEventArgs e)
    {
        var relay = RelayBox.Text.Trim().TrimEnd('/');
        Save(p => p.Relay = relay.Length == 0 || relay == Native.DefaultRelay ? null : relay);
    }

    void RelayBox_LostFocus(object sender, RoutedEventArgs e) => StatusPoller.Refresh();

    async void CheckNow_Click(object sender, RoutedEventArgs e)
    {
        CheckNow.IsEnabled = false;
        UpdateStatus.Text = "Checking for updates…";
        UpdateStatus.Text = await Updater.CheckAsync(true);
        CheckNow.IsEnabled = true;
    }
}
