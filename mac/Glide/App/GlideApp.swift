import GlideCore
import Sparkle
import SwiftUI

@main
enum Main {
    static func main() {
        // ssh's ProxyCommand runs this executable: no app, no windows.
        if SSH.proxyRequested { exit(SSH.runProxy()) }
        if let sharing = TestMode.arg("--sharing") { exit(GlideHost.command(sharing)) }
        GlideApp.main()
    }
}

struct GlideApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate

    var body: some Scene {
        Window("Glide", id: "main") {
            HomeView()
                .frame(minWidth: 640, minHeight: 400)
        }
        .defaultSize(width: 980, height: 640)
        .commands {
            GlideCommands(updater: appDelegate.updater)
        }

        Settings {
            SettingsView(updater: appDelegate.updater)
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate, SPUUpdaterDelegate {
    private var updaterController: SPUStandardUpdaterController?
    private var pendingInstall: (() -> Void)?
    private var installTimer: Timer?
    private static let relaunchedKey = "relaunchedForUpdate"
    private static let checkAfterUpdateKey = "checkAfterUpdate"
    static weak var shared: AppDelegate?

    var updater: SPUUpdater? { updaterController?.updater }

    override init() {
        super.init()
        Self.shared = self
        if !Snapshots.requested && !Snapshots.showSample && !TestMode.active {
            updaterController = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: self, userDriverDelegate: nil)
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        if Snapshots.requested {
            Snapshots.render()
            return
        }
        if TestMode.active {
            TestMode.run()
            return
        }
        if Snapshots.showSample {
            Snapshots.showOnScreen()
            return
        }
        PCStore.shared.syncSSH()
        // Back from a silent update: stay out of the way.
        if UserDefaults.standard.bool(forKey: Self.relaunchedKey) {
            UserDefaults.standard.removeObject(forKey: Self.relaunchedKey)
            DispatchQueue.main.async { NSApp.hide(nil) }
            // A newer release may have come out while this one waited to install.
            DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in self?.updater?.checkForUpdatesInBackground() }
        }
        if UserDefaults.standard.bool(forKey: Self.checkAfterUpdateKey) {
            UserDefaults.standard.removeObject(forKey: Self.checkAfterUpdateKey)
            DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in self?.updater?.checkForUpdates() }
        }
        if let wait = UpdateTest.quitAfter {
            NSApp.windows.forEach { $0.orderOut(nil) }
            updater?.checkForUpdatesInBackground()
            DispatchQueue.main.asyncAfter(deadline: .now() + wait) { NSApp.terminate(nil) }
        }
        NotificationCenter.default.addObserver(forName: NSApplication.didResignActiveNotification, object: nil, queue: .main) { [weak self] _ in
            DispatchQueue.main.asyncAfter(deadline: .now() + 10) { self?.installIfIdle() }
        }
    }

    // MARK: Updates

    /// An update finished downloading. Sparkle installs it when Glide quits;
    /// install it sooner, the moment Glide sits in the background with no sessions.
    func updater(_ updater: SPUUpdater, willInstallUpdateOnQuit item: SUAppcastItem, immediateInstallationBlock immediateInstallHandler: @escaping () -> Void) -> Bool {
        pendingInstall = immediateInstallHandler
        installTimer?.invalidate()
        installTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in self?.installIfIdle() }
        installIfIdle()
        return true
    }

    /// Check Now and Check for Updates…. While a downloaded update waits for
    /// Glide to go idle, Sparkle ignores new checks, so install it now instead;
    /// the relaunched Glide then checks for anything newer.
    func checkForUpdates() {
        guard let install = pendingInstall else {
            updater?.checkForUpdates()
            return
        }
        pendingInstall = nil
        installTimer?.invalidate()
        installTimer = nil
        UserDefaults.standard.set(true, forKey: Self.checkAfterUpdateKey)
        install()
    }

    func installIfIdle() {
        guard let install = pendingInstall, SessionController.open.isEmpty, !NSApp.isActive || UpdateTest.quitAfter != nil else { return }
        pendingInstall = nil
        installTimer?.invalidate()
        installTimer = nil
        UserDefaults.standard.set(true, forKey: Self.relaunchedKey)
        install()
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        let open = SessionController.open.values.filter { $0.stats.connected }
        guard !open.isEmpty else { return .terminateNow }
        let a = NSAlert()
        a.messageText = open.count == 1 ? "Quit Glide and disconnect from \(open[0].pc.displayName)?" : "Quit Glide and end \(open.count) sessions?"
        a.addButton(withTitle: "Quit")
        a.addButton(withTitle: "Cancel")
        return a.runModal() == .alertFirstButtonReturn ? .terminateNow : .terminateCancel
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    /// The Dock icon with no window showing brings the PC list back.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        guard !flag else { return true }
        HomeWindow.show()
        return false
    }
}

/// The PC list ("main"). It goes away while a session is connected, so the
/// session is the only window, and comes back when the last session closes.
enum HomeWindow {
    private static var open: OpenWindowAction?

    static func register(_ action: OpenWindowAction) {
        open = action
    }

    static var window: NSWindow? {
        NSApp.windows.first { w in
            guard let id = w.identifier?.rawValue else { return false }
            return id == "main" || id.hasPrefix("main-")
        }
    }

    static func hide() {
        window?.orderOut(nil)
    }

    static func show() {
        if let w = window {
            w.makeKeyAndOrderFront(nil)
        } else {
            open?(id: "main")
        }
        NSApp.activate(ignoringOtherApps: true)
    }
}

/// Which session window is in front, for the Session menu.
final class SessionFocus: ObservableObject {
    static let shared = SessionFocus()
    @Published var controller: SessionController?
    @Published var displays: [DisplayInfo] = []
    @Published var activeDisplay: UInt32 = 0
    @Published var matchResolution = false
    @Published var platform = HostPlatform.other
}

struct GlideCommands: Commands {
    let updater: SPUUpdater?
    @ObservedObject private var focus = SessionFocus.shared
    @Environment(\.openWindow) private var openWindow

    var body: some Commands {
        let _ = HomeWindow.register(openWindow)
        CommandGroup(after: .appInfo) {
            Button("Check for Updates…") { AppDelegate.shared?.checkForUpdates() }
                .disabled(updater == nil)
        }
        CommandGroup(replacing: .newItem) {
            Button("Add PC…") {
                openWindow(id: "main")
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
                    NotificationCenter.default.post(name: .glideAddPC, object: nil)
                }
            }
            .keyboardShortcut("n")
        }
        CommandMenu("Session") {
            let c = focus.controller
            // Only Windows has them; a Mac or Linux session goes without.
            if c == nil || focus.platform.hasWindowsFeatures {
                Button("Send Ctrl+Alt+Del") { c?.sendCtrlAltDel(nil) }
                    .disabled(c == nil)
                Button("Unlock PC") { c?.unlockPC(nil) }
                    .disabled(c == nil)
                Divider()
            }
            Menu("Display") {
                ForEach(focus.displays, id: \.id) { d in
                    Toggle(isOn: Binding(get: { focus.activeDisplay == d.id }, set: { _ in c?.select(display: d.id) })) {
                        Text(displayTitle(d))
                    }
                }
            }
            .disabled(c == nil || focus.displays.count < 2)
            Toggle("Fit PC to Window", isOn: Binding(get: { focus.matchResolution }, set: { _ in c?.toggleMatchResolution(nil) }))
                .disabled(c == nil)
            Button("Refresh Screen") { c?.refreshScreen(nil) }
                .disabled(c == nil)
            Divider()
            Button("Show Connection Information") { c?.showConnectionInfo(nil) }
                .disabled(c == nil)
            Divider()
            Button("Disconnect") { c?.disconnectSession(nil) }
                .disabled(c == nil)
        }
    }

    private func displayTitle(_ d: DisplayInfo) -> String {
        let index = (focus.displays.firstIndex(of: d) ?? 0) + 1
        return "Display \(index) (\(d.width) × \(d.height))"
    }
}

/// `Glide --connect <ID> [--password PW] [--relay URL] [--quit-after S]
///  [--identity-file FILE] [--unlock-secret PIN] [--click X,Y] [--type-text TEXT] [--save-frame FILE.png]
///  [--full-screen] [--resize-to WxH]`:
/// connects without touching saved PCs or secrets and prints stats.
/// `--unlock-secret` stands in for a saved Windows sign-in.
enum TestMode {
    static func arg(_ name: String) -> String? {
        let a = CommandLine.arguments
        guard let i = a.firstIndex(of: name), i + 1 < a.count else { return nil }
        return a[i + 1]
    }

    static var active: Bool { arg("--connect") != nil }
    static var password: String? { arg("--password") }

    static func run() {
        let id = PC.digits(arg("--connect") ?? "")
        Prefs.relayOverride = arg("--relay")
        Prefs.unlockSecretOverride = arg("--unlock-secret")
        AudioPlayer.muted = true
        // --identity-file keeps one test identity across runs (reconnecting without the password).
        let idFile = arg("--identity-file")
        if let f = idFile, let saved = try? String(contentsOfFile: f, encoding: .utf8), !saved.isEmpty {
            Prefs.identityOverride = saved
        } else {
            let p = glide_generate_identity()!
            Prefs.identityOverride = String(cString: p)
            glide_string_free(p)
            if let f = idFile { try? Prefs.identityOverride?.write(toFile: f, atomically: true, encoding: .utf8) }
        }
        var pc = PC(hostID: id, friendlyName: "Test PC")
        pc.startFullScreen = CommandLine.arguments.contains("--full-screen")
        PCStore.shared.useSampleData([pc], online: [:], thumbnails: [:])
        NSApp.windows.forEach { $0.orderOut(nil) }
        NSApp.activate(ignoringOtherApps: true)
        SessionController.connect(pc)
        if let at = arg("--click")?.split(separator: ",").compactMap({ Double($0) }), at.count == 2 {
            DispatchQueue.main.asyncAfter(deadline: .now() + 4) {
                SessionController.open[pc.id]?.testClick(x: at[0], y: at[1])
                print("TEST clicked \(Int(at[0])),\(Int(at[1]))")
            }
        }
        // --resize-to resizes the window halfway through, like a person would.
        if let size = arg("--resize-to")?.split(separator: "x").compactMap({ Double($0) }), size.count == 2 {
            let at = (Double(arg("--quit-after") ?? "10") ?? 10) / 2
            DispatchQueue.main.asyncAfter(deadline: .now() + at) {
                SessionController.open[pc.id]?.testResize(width: size[0], height: size[1])
                print("TEST resized to \(Int(size[0]))x\(Int(size[1]))")
            }
        }
        if let text = arg("--type-text") {
            DispatchQueue.main.asyncAfter(deadline: .now() + 6) {
                SessionController.open[pc.id]?.testType(text) { print("TEST typed \($0) key events"); fflush(stdout) }
            }
        }
        let seconds = Double(arg("--quit-after") ?? "10") ?? 10
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds) {
            if let c = SessionController.open[pc.id] {
                if let path = arg("--save-frame") {
                    print(c.saveFrame(to: path) ? "TEST saved frame to \(path)" : "TEST no frame to save")
                }
                print(c.testReport())
            } else {
                print("TEST no session")
            }
            fflush(stdout)
            exit(0)
        }
    }
}

/// `Glide --update-test <seconds>`: checks for an update in the background,
/// lets Sparkle install it, then quits.
enum UpdateTest {
    static var quitAfter: Double? {
        TestMode.arg("--update-test").flatMap(Double.init)
    }
}
