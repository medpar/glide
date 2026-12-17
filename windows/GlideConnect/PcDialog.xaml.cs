using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace GlideConnect;

/// <summary>Add PC and Edit PC, as the Mac app's editor.</summary>
public sealed partial class PcDialog : ContentDialog
{
    readonly Pc pc;
    readonly bool isNew;

    public PcDialog(Pc? existing)
    {
        InitializeComponent();
        isNew = existing == null;
        pc = existing?.Copy() ?? new Pc();
        Title = isNew ? "Add PC" : "Edit PC";
        PrimaryButtonText = isNew ? "Add" : "Save";

        IdBox.Text = Pc.FormatId(pc.HostId);
        NameBox.Text = pc.FriendlyName ?? "";
        NameBox.PlaceholderText = string.IsNullOrEmpty(pc.HostName) ? "Optional" : pc.HostName;
        SignInBox.PlaceholderText = !isNew && Store.HasUnlockSecret(pc.Id) ? "Saved" : "Optional";
        ReconnectBox.IsChecked = pc.Reconnect;
        SwapBox.IsChecked = pc.SwapMouseButtons;
        FullScreenBox.IsChecked = pc.StartFullScreen;
        FitBox.IsChecked = pc.FitToWindow;
        foreach (var (title, _) in Choices.Clipboard) ClipboardBox.Items.Add(title);
        foreach (var (title, _) in Choices.Sound) SoundBox.Items.Add(title);
        ClipboardBox.SelectedIndex = Math.Max(0, Array.FindIndex(Choices.Clipboard, c => c.Wire == pc.Clipboard));
        SoundBox.SelectedIndex = Math.Max(0, Array.FindIndex(Choices.Sound, c => c.Wire == pc.Sound));
        ShowFitHint();
        Validate();
    }

    void IdBox_TextChanged(object sender, TextChangedEventArgs e)
    {
        // Digits only, grouped once all nine are there, as Glide shows the ID.
        var digits = Pc.Digits(IdBox.Text);
        if (digits.Length > 9) digits = digits[..9];
        var formatted = digits.Length == 9 ? Pc.FormatId(digits) : digits;
        if (formatted != IdBox.Text)
        {
            IdBox.Text = formatted;
            IdBox.SelectionStart = formatted.Length;
        }
        Validate();
    }

    void Validate()
    {
        var digits = Pc.Digits(IdBox.Text);
        var duplicate = App.Store.Pcs.Find(p => p.HostId == digits && p.Id != pc.Id);
        IdHint.Text = duplicate != null ? $"Already added as “{duplicate.DisplayName}”." : "The 9-digit ID shown in Glide on the PC.";
        IsPrimaryButtonEnabled = Pc.ValidId(digits);
    }

    void Tabs_SelectionChanged(SelectorBar sender, SelectorBarSelectionChangedEventArgs args)
    {
        if (GeneralPanel is null) return;
        var tab = sender.Items.IndexOf(sender.SelectedItem);
        GeneralPanel.Visibility = tab == 0 ? Visibility.Visible : Visibility.Collapsed;
        DisplayPanel.Visibility = tab == 1 ? Visibility.Visible : Visibility.Collapsed;
        DevicesPanel.Visibility = tab == 2 ? Visibility.Visible : Visibility.Collapsed;
    }

    void FitBox_Click(object sender, RoutedEventArgs e) => ShowFitHint();

    void ShowFitHint() => FitHint.Text = FitBox.IsChecked == true
        ? "While you're connected, the PC gets a screen the size of the window and its own screen turns off."
        : "The PC keeps its own resolution, scaled to fit the window.";

    public void Save()
    {
        var id = Pc.Digits(IdBox.Text);
        if (id != pc.HostId)
        {
            // Another PC: what was learned about the old one doesn't apply.
            pc.PinnedKey = null;
            pc.HostName = null;
            pc.LastConnected = null;
        }
        pc.HostId = id;
        pc.FriendlyName = string.IsNullOrWhiteSpace(NameBox.Text) ? null : NameBox.Text.Trim();
        pc.Reconnect = ReconnectBox.IsChecked == true;
        pc.SwapMouseButtons = SwapBox.IsChecked == true;
        pc.StartFullScreen = FullScreenBox.IsChecked == true;
        pc.FitToWindow = FitBox.IsChecked == true;
        pc.Clipboard = Choices.Clipboard[Math.Max(0, ClipboardBox.SelectedIndex)].Wire;
        pc.Sound = Choices.Sound[Math.Max(0, SoundBox.SelectedIndex)].Wire;
        App.Store.Upsert(pc);
        if (SignInBox.Password.Length > 0) Store.SetUnlockSecret(pc.Id, SignInBox.Password);
    }
}
