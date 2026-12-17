import SwiftUI

/// `Glide --render-snapshots <dir>` renders the main screens to PNGs with
/// sample data (used to review the UI without touching saved PCs).
enum Snapshots {
    static var requested: Bool { CommandLine.arguments.contains("--render-snapshots") }
    /// `Glide --show-sample [--appearance dark|light] [--settings]`: the real
    /// windows on screen with sample PCs, for checking the design. Writes nothing.
    static var showSample: Bool { CommandLine.arguments.contains("--show-sample") }
    /// `--show-sample --edit <tab>` also opens Edit PC on that tab.
    static var editorTab: Int? { showSample ? TestMode.arg("--edit").flatMap(Int.init) : nil }
    /// `--show-sample --select` selects the favorite PC, so its tile shows the "…" button.
    static var selectFavorite: Bool { showSample && CommandLine.arguments.contains("--select") }

    static func showOnScreen() {
        loadSampleData()
        NSApp.activate(ignoringOtherApps: true)
        if let i = CommandLine.arguments.firstIndex(of: "--appearance"), i + 1 < CommandLine.arguments.count {
            NSApp.appearance = NSAppearance(named: CommandLine.arguments[i + 1] == "dark" ? .darkAqua : .aqua)
        }
        if CommandLine.arguments.contains("--settings") {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
                // The same menu item as ⌘, in the app menu.
                if let menu = NSApp.mainMenu?.items.first?.submenu,
                   let i = menu.items.firstIndex(where: { $0.keyEquivalent == "," }) {
                    menu.performActionForItem(at: i)
                }
            }
        }
        // Some setups (a CI Mac) never present the main window scene; host the
        // same view in a window of our own so the design can still be seen.
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
            let shown = NSApp.windows.filter { $0.isVisible && $0.styleMask.contains(.titled) }
            // With window numbers, for `screencapture -l` of one window.
            print("sample windows: \(shown.map { "\($0.title) \(Int($0.frame.width))x\(Int($0.frame.height)) #\($0.windowNumber)" })")
            fflush(stdout)
            guard !shown.contains(where: { $0.frame.width >= 600 }) else { return }
            let controller = NSHostingController(rootView: HomeView().frame(minWidth: 640, minHeight: 400))
            controller.sceneBridgingOptions = [.toolbars, .title]
            let win = NSWindow(contentViewController: controller)
            win.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
            win.title = "Glide"
            win.setContentSize(NSSize(width: 980, height: 640))
            win.center()
            win.makeKeyAndOrderFront(nil)
            fallbackWindow = win
            print("opened the main window directly")
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 2.5) {
            guard CommandLine.arguments.contains("--settings") else { return }
            if let open = NSApp.windows.first(where: { $0.isVisible && $0.styleMask.contains(.titled) && $0.frame.width < 600 }) {
                open.makeKeyAndOrderFront(nil)
                return
            }
            let controller = NSHostingController(rootView: SettingsView(updater: nil))
            controller.sceneBridgingOptions = [.toolbars, .title]
            let win = NSWindow(contentViewController: controller)
            win.styleMask = [.titled, .closable]
            win.toolbarStyle = .preference
            win.center()
            win.makeKeyAndOrderFront(nil)
            settingsWindow = win
            print("opened Settings directly")
        }
    }

    private static var settingsWindow: NSWindow?

    private static var fallbackWindow: NSWindow?

    @discardableResult
    private static func loadSampleData() -> PC {
        let work = PC(hostID: "482915730", friendlyName: "Work laptop", hostName: "LAPTOP-7Q2HK", favorite: true,
                      lastConnected: Date().addingTimeInterval(-3600))
        let home = PC(hostID: "731406289", hostName: "DESKTOP-STUDIO", lastConnected: Date().addingTimeInterval(-86400 * 3))
        let lab = PC(hostID: "905112874", friendlyName: "Lab PC")
        PCStore.shared.useSampleData([work, home, lab], online: [work.hostID: true, home.hostID: false],
                                     thumbnails: [work.id: fakeDesktop(), home.id: fakeDesktop(dark: true)])
        return work
    }

    private final class OffscreenWindow: NSWindow {
        override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect { frameRect }
    }

    static func render() {
        let args = CommandLine.arguments
        guard let i = args.firstIndex(of: "--render-snapshots"), i + 1 < args.count else { exit(2) }
        let dir = URL(fileURLWithPath: args[i + 1], isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        NSApp.setActivationPolicy(.accessory)
        NSApp.windows.forEach { $0.orderOut(nil) }

        let work = loadSampleData()

        for (name, look) in [("light", NSAppearance.Name.aqua), ("dark", .darkAqua)] {
            shoot(HomeView(), size: CGSize(width: 980, height: 640), look: look, name: "home-\(name)", dir: dir)
            shoot(PCEditor(pc: work, isNew: false), size: CGSize(width: 500, height: 330), look: look, name: "editor-\(name)", dir: dir)
            shoot(PCEditor(pc: work, isNew: false, tab: 1), size: CGSize(width: 500, height: 330), look: look, name: "editor-display-\(name)", dir: dir)
            shoot(PCEditor(pc: work, isNew: false, tab: 2), size: CGSize(width: 500, height: 330), look: look, name: "editor-devices-\(name)", dir: dir)
            shoot(SettingsView(updater: nil), size: CGSize(width: 520, height: 400), look: look, name: "settings-\(name)", dir: dir)
            shoot(KeyboardSettings(accessibility: false), size: CGSize(width: 520, height: 520), look: look, name: "settings-keyboard-\(name)", dir: dir)
            shoot(ConnectionInfoView(stats: sampleStats(), pcName: "Work laptop"), size: CGSize(width: 340, height: 440), look: look, name: "info-\(name)", dir: dir)
            for (state, model) in sampleSharing() {
                shoot(SharingSettings(model: model), size: CGSize(width: 520, height: 560), look: look, name: "sharing-\(state)-\(name)", dir: dir)
            }
            shoot(PasswordSheet(isNew: true) { _, _ in }, size: CGSize(width: 400, height: 200), look: look, name: "sharing-password-\(name)", dir: dir)
        }
        // A Mac among the PCs: its symbol, and Edit without "Windows sign-in".
        var mac = PC(hostID: "318274650", friendlyName: "Studio Mac", hostName: "Studio", lastConnected: Date().addingTimeInterval(-7200))
        mac.hostOS = "macOS 15.2"
        let pcs = PCStore.shared.pcs
        PCStore.shared.useSampleData(pcs.filter { !$0.favorite } + [mac], online: [mac.hostID: true], thumbnails: [:])
        for (name, look) in [("light", NSAppearance.Name.aqua), ("dark", .darkAqua)] {
            shoot(HomeView(), size: CGSize(width: 980, height: 640), look: look, name: "home-mac-\(name)", dir: dir)
            shoot(PCEditor(pc: mac, isNew: false), size: CGSize(width: 500, height: 330), look: look, name: "editor-mac-\(name)", dir: dir)
        }
        let states: [(String, SessionOverlayModel.Phase, Bool)] = [
            ("connecting", .connecting("Securing the connection…"), false),
            ("password", .password(wrong: true), false),
            ("reconnecting", .reconnecting(attempt: 2, of: 20), true),
            ("failed", .failed(SessionError(code: "offline", message: nil)), false),
        ]
        for (name, phase, picture) in states {
            let m = SessionOverlayModel()
            m.phase = phase
            m.hasPicture = picture
            shoot(ZStack { Color.gray; SessionOverlay(model: m) }, size: CGSize(width: 900, height: 560), look: .darkAqua, name: "session-\(name)", dir: dir, titled: false)
        }
        exit(0)
    }

    /// Settings › Sharing as it looks off, waiting for approval, and on.
    private static func sampleSharing() -> [(String, SharingModel)] {
        let now = UInt64(Date().timeIntervalSince1970)
        let devices = [SharingStatus.Device(key: "k1", name: "Work MacBook", last_seen: now - 3600 * 3),
                       SharingStatus.Device(key: "k2", name: "Mac mini", last_seen: now - 86400 * 4)]
        let ready = SharingStatus(id: "318 274 650", online: true, has_password: true, allow_new_devices: false, devices: devices,
                                  permissions: .init(screen_recording: false, accessibility: true))
        let connected = SharingStatus(id: "318 274 650", online: true, session: .init(name: "Work MacBook"), has_password: true,
                                      allow_new_devices: true, devices: devices, permissions: .init(screen_recording: true, accessibility: true))
        let fresh = SharingStatus(id: "318 274 650", online: true, has_password: false, allow_new_devices: true, devices: [])
        return [
            ("off", SharingModel(registration: .off, status: nil)),
            ("approval", SharingModel(registration: .needsApproval, status: nil)),
            ("new", SharingModel(registration: .on, status: fresh)),
            ("ready", SharingModel(registration: .on, status: ready)),
            ("connected", SharingModel(registration: .on, status: connected)),
        ]
    }

    private static func sampleStats() -> SessionStatsModel {
        let s = SessionStatsModel()
        s.connected = true
        s.path = .lan
        s.rttMs = 3
        s.latencyMs = 21
        s.fps = 60
        s.kbps = 8400
        s.resolution = "1920 × 1080"
        s.encoder = "Intel® Quick Sync Video H.264"
        return s
    }

    private static func shoot<V: View>(_ view: V, size: CGSize, look: NSAppearance.Name, name: String, dir: URL, titled: Bool = true) {
        let controller = NSHostingController(rootView: view.frame(width: size.width, height: size.height))
        controller.sceneBridgingOptions = [.toolbars, .title]
        let style: NSWindow.StyleMask = titled ? [.titled, .closable, .miniaturizable, .resizable] : [.borderless]
        let win = OffscreenWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: style, backing: .buffered, defer: false)
        win.appearance = NSAppearance(named: look)
        win.contentViewController = controller
        win.setContentSize(size)
        win.setFrameOrigin(NSPoint(x: -8000, y: -8000))
        win.orderFront(nil)
        RunLoop.main.run(until: Date().addingTimeInterval(0.8))
        let target = win.contentView?.superview ?? win.contentView!
        if let rep = target.bitmapImageRepForCachingDisplay(in: target.bounds) {
            target.cacheDisplay(in: target.bounds, to: rep)
            try? rep.representation(using: .png, properties: [:])?.write(to: dir.appendingPathComponent("\(name).png"))
        }
        win.orderOut(nil)
    }

    /// A stand-in Windows desktop for sample thumbnails.
    private static func fakeDesktop(dark: Bool = false) -> NSImage {
        let w = 640, h = 400
        let img = NSImage(size: NSSize(width: w, height: h))
        img.lockFocus()
        let ctx = NSGraphicsContext.current!.cgContext
        let colors = dark
            ? [CGColor(red: 0.10, green: 0.12, blue: 0.22, alpha: 1), CGColor(red: 0.28, green: 0.20, blue: 0.42, alpha: 1)]
            : [CGColor(red: 0.20, green: 0.45, blue: 0.85, alpha: 1), CGColor(red: 0.55, green: 0.78, blue: 0.98, alpha: 1)]
        let g = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB), colors: colors as CFArray, locations: [0, 1])!
        ctx.drawLinearGradient(g, start: .zero, end: CGPoint(x: w, y: h), options: [])
        ctx.setFillColor(CGColor(gray: dark ? 0.12 : 0.95, alpha: 0.92))
        ctx.fill(CGRect(x: 0, y: 0, width: w, height: 26))
        ctx.setFillColor(CGColor(gray: 1, alpha: dark ? 0.9 : 0.97))
        ctx.fill(CGRect(x: 90, y: 90, width: 380, height: 250))
        ctx.setFillColor(CGColor(gray: 0.9, alpha: 1))
        ctx.fill(CGRect(x: 90, y: 310, width: 380, height: 30))
        img.unlockFocus()
        return img
    }
}
