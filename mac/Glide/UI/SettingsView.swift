import Sparkle
import SwiftUI

struct SettingsView: View {
    let updater: SPUUpdater?
    @State private var tab = SettingsView.firstTab

    enum Tab: String { case general, keyboard, trackpad, sharing, advanced }

    /// `--settings-tab <name>` opens Settings on that tab (screenshots).
    private static var firstTab: Tab { TestMode.arg("--settings-tab").flatMap(Tab.init(rawValue:)) ?? .general }

    var body: some View {
        TabView(selection: $tab) {
            GeneralSettings(updater: updater)
                .tabItem { Label("General", systemImage: "gearshape") }
                .tag(Tab.general)
            KeyboardSettings()
                .tabItem { Label("Keyboard", systemImage: "keyboard") }
                .tag(Tab.keyboard)
            TrackpadSettings()
                .tabItem { Label("Trackpad", systemImage: "rectangle.and.hand.point.up.left") }
                .tag(Tab.trackpad)
            SharingSettings()
                .tabItem { Label("Sharing", systemImage: "rectangle.inset.filled.and.person.filled") }
                .tag(Tab.sharing)
            AdvancedSettings()
                .tabItem { Label("Advanced", systemImage: "slider.horizontal.3") }
                .tag(Tab.advanced)
        }
        .frame(width: 520)
    }
}

private struct GeneralSettings: View {
    let updater: SPUUpdater?
    @State private var deviceName = Prefs.deviceName
    @AppStorage("showThumbnails") private var showThumbnails = true
    @State private var autoUpdate = true

    var body: some View {
        Form {
            Section {
                TextField("Mac name", text: $deviceName)
                    .onSubmit { Prefs.deviceName = deviceName }
                    .onChange(of: deviceName) { _, v in Prefs.deviceName = v }
            } footer: {
                Text("How this Mac appears in Glide on your PCs.").foregroundStyle(.secondary)
            }
            Section {
                Toggle("Show screenshots in thumbnails", isOn: $showThumbnails)
            }
            Section {
                Toggle("Install updates automatically", isOn: $autoUpdate)
                    .onChange(of: autoUpdate) { _, v in
                        updater?.automaticallyChecksForUpdates = v
                        updater?.automaticallyDownloadsUpdates = v
                    }
                LabeledContent("Version \(Bundle.main.shortVersion)") {
                    Button("Check Now") { AppDelegate.shared?.checkForUpdates() }
                        .disabled(updater == nil)
                }
            }
        }
        .formStyle(.grouped)
        .fixedSize(horizontal: false, vertical: true)
        .background(NoInitialFocus())
        .onAppear {
            autoUpdate = updater?.automaticallyDownloadsUpdates ?? true
        }
    }
}

/// Settings opens with nothing focused; macOS would otherwise select the Mac
/// name as soon as the window appears.
private struct NoInitialFocus: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView { Probe() }
    func updateNSView(_ nsView: NSView, context: Context) {}

    final class Probe: NSView {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard let window else { return }
            for delay in [0.0, 0.15] {
                DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak window] in
                    if let window, window.firstResponder is NSText { window.makeFirstResponder(nil) }
                }
            }
        }
    }
}

struct KeyboardSettings: View {
    @State private var mode = Prefs.keyboardMode
    @State private var accessibility: Bool

    init(accessibility: Bool = ShortcutTap.allowed) {
        _accessibility = State(initialValue: accessibility)
    }

    var body: some View {
        Form {
            Section {
                Picker("Keyboard", selection: $mode) {
                    ForEach(KeyboardMode.allCases) { m in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(m.title)
                            Text(m.detail).font(.system(size: 11)).foregroundStyle(.secondary)
                        }
                        .tag(m)
                    }
                }
                .pickerStyle(.radioGroup)
                .onChange(of: mode) { _, v in
                    Prefs.keyboardMode = v
                    NotificationCenter.default.post(name: .glideKeyboardModeChanged, object: nil)
                }
            }
            Section {
                LabeledContent("Ctrl+Alt+Del", value: "⌃⌥⌦")
                LabeledContent("Windows key", value: mode == .mac ? "⌘ on its own" : "⌘")
                LabeledContent("Snap windows", value: "⌘ arrow keys")
                LabeledContent("Full screen", value: "⌃⌘F")
            }
            if !accessibility {
                Section {
                    LabeledContent("Accessibility access") {
                        Button("Allow…", action: allowAccessibility)
                    }
                } footer: {
                    Text("Lets ⌘ arrow keys reach the PC in full screen when another Mac app also uses them.")
                        .foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped)
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            accessibility = ShortcutTap.allowed
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private func allowAccessibility() {
        if Prefs.askedForAccessibility {
            NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")!)
        } else {
            ShortcutTap.askOnce()
        }
    }
}

private struct TrackpadSettings: View {
    @State private var pinch = Prefs.pinchToZoom
    @State private var swipe = Prefs.swipeGestures

    var body: some View {
        Form {
            Section {
                Toggle("Pinch to zoom", isOn: $pinch)
                    .onChange(of: pinch) { _, v in Prefs.pinchToZoom = v }
            } footer: {
                Text("Sends Ctrl and the scroll wheel, which zooms in most Windows apps.").foregroundStyle(.secondary)
            }
            Section {
                Toggle("Swipe with three fingers", isOn: $swipe)
                    .onChange(of: swipe) { _, v in Prefs.swipeGestures = v }
            } footer: {
                Text("Swipe up for Task View, left or right to switch desktops. Works when Trackpad settings use three fingers to swipe between pages.")
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .fixedSize(horizontal: false, vertical: true)
    }
}

private struct AdvancedSettings: View {
    @State private var hevc = Prefs.preferHEVC
    @State private var direct = Prefs.allowDirect
    @State private var bitrate = Prefs.maxBitrateKbps
    @State private var relay = Prefs.hasRelay ? Prefs.relay : ""

    var body: some View {
        Form {
            Section {
                Toggle("Use HEVC when the PC supports it", isOn: $hevc)
                    .onChange(of: hevc) { _, v in Prefs.preferHEVC = v }
                    .disabled(!VideoDecoder.hevcSupported)
                Picker("Bandwidth limit", selection: $bitrate) {
                    Text("Automatic").tag(0)
                    Text("5 Mbps").tag(5_000)
                    Text("10 Mbps").tag(10_000)
                    Text("20 Mbps").tag(20_000)
                    Text("50 Mbps").tag(50_000)
                    Text("100 Mbps").tag(100_000)
                }
                .onChange(of: bitrate) { _, v in Prefs.maxBitrateKbps = v }
            } footer: {
                Text("HEVC keeps text sharper at the same bandwidth. Changes apply to new connections.").foregroundStyle(.secondary)
            }
            Section {
                Toggle("Allow direct connections", isOn: $direct)
                    .onChange(of: direct) { _, v in Prefs.allowDirect = v }
                TextField("Relay", text: $relay, prompt: Text("https://glide-relay.example.workers.dev"))
                    .onSubmit { Prefs.relay = relay }
                    .onChange(of: relay) { _, v in Prefs.relay = v }
            } footer: {
                Text("Glide connects to the PC directly when the network allows it and uses the relay otherwise.").foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .fixedSize(horizontal: false, vertical: true)
    }
}

extension Bundle {
    var shortVersion: String { infoDictionary?["CFBundleShortVersionString"] as? String ?? "1.0" }
}

extension Notification.Name {
    static let glideKeyboardModeChanged = Notification.Name("glideKeyboardModeChanged")
}
