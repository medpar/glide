import AppKit
import Carbon.HIToolbox
import CoreImage
import GlideCore
import SwiftUI

final class SessionStatsModel: ObservableObject {
    @Published var path: PathKind = .relay
    @Published var rttMs: Double = 0
    @Published var latencyMs: Double = 0
    @Published var fps: Double = 0
    @Published var kbps: Int = 0
    @Published var resolution = "–"
    @Published var encoder = "–"
    @Published var connected = false
}

/// Running figures for last-session.json.
final class SessionReport {
    private var started: Date?
    private var rtts: [Double] = []
    private var latencies: [Double] = []
    private var fpsMax = 0.0
    private var kbpsMax = 0
    private var lastWrite = Date.distantPast
    var reconnects = 0

    var due: Bool { Date().timeIntervalSince(lastWrite) > 5 }

    func add(_ s: ClientStats) {
        if started == nil { started = Date() }
        if s.rtt_ms > 0 { rtts.append(Double(s.rtt_ms)) }
        if s.fps > 0 && s.latency_ms > 0 { latencies.append(Double(s.latency_ms)) }
        if rtts.count > 7200 { rtts.removeFirst(3600) }
        if latencies.count > 7200 { latencies.removeFirst(3600) }
        fpsMax = max(fpsMax, Double(s.fps))
        kbpsMax = max(kbpsMax, Int(s.kbps))
    }

    func write(_ fields: [String: Any]) {
        guard let started else { return }
        lastWrite = Date()
        let median = { (v: [Double]) -> Int in v.isEmpty ? 0 : Int(v.sorted()[v.count / 2].rounded()) }
        var all = fields
        let iso = ISO8601DateFormatter()
        all["started"] = iso.string(from: started)
        all["updated"] = iso.string(from: lastWrite)
        all["round_trip_ms_median"] = median(rtts)
        all["latency_ms_median"] = median(latencies)
        all["fps_max"] = Int(fpsMax.rounded())
        all["mbps_max"] = Double(kbpsMax / 100) / 10
        all["reconnects"] = reconnects
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Glide", isDirectory: true)
        guard let data = try? JSONSerialization.data(withJSONObject: all, options: [.prettyPrinted, .sortedKeys]) else { return }
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try? data.write(to: dir.appendingPathComponent("last-session.json"), options: .atomic)
    }
}

/// Exponentially weighted average, safe to feed from any thread.
final class RunningAverage {
    private let lock = NSLock()
    private var value: Double?
    func add(_ v: Double) {
        lock.lock()
        value = value.map { $0 * 0.9 + v * 0.1 } ?? v
        lock.unlock()
    }
    var current: Double? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

/// One session window: connection lifecycle, video pipeline, input,
/// clipboard, reconnection and the Session menu actions.
final class SessionController: NSWindowController, NSWindowDelegate, RemoteSessionDelegate, NSMenuItemValidation {
    static private(set) var open: [UUID: SessionController] = [:]

    let pcID: UUID
    private(set) var pc: PC
    let stats = SessionStatsModel()
    private(set) var hostInfo: HostInfo?

    private var session: RemoteSession?
    private let renderer: Renderer
    private let sessionView: SessionView
    private let decoder = VideoDecoder()
    private let overlay = SessionOverlayModel()
    private let overlayHost: NSHostingView<SessionOverlay>
    private let clipboard: ClipboardSync
    private var connectedOnce = false
    private var gotFrame = false
    private var frameSize = CGSize.zero
    private var reconnectAttempt = 0
    private let maxAttempts = 20
    private var reconnectTimer: Timer?
    private var activity: NSObjectProtocol?
    private var autoUnlockUntil = Date.distantPast
    /// Desktop states in the order the PC reported them (test report).
    private var desktopHistory: [String] = []
    /// Per-second latency while frames flow (test report).
    private var testLatencies: [Double] = []
    private var closing = false
    private let displayLatency = RunningAverage()
    private let counterLock = NSLock()
    private var decodedFrames = 0
    private var presentedFrames = 0
    private var lastError: SessionError?
    private var wakeObserver: NSObjectProtocol?
    private var keyboardObserver: NSObjectProtocol?
    /// Last desktop size, DPI scale and frame rate asked of the PC, and the pending request.
    private struct FitSpec: Equatable {
        let size: CGSize
        let scalePercent: Int
        let maxFps: Int
    }
    private var lastFit: FitSpec?
    private var fitWork: DispatchWorkItem?

    // MARK: Opening

    static func connect(_ pc: PC) {
        if let c = open[pc.id] {
            c.window?.makeKeyAndOrderFront(nil)
            return
        }
        guard let renderer = Renderer() else {
            let a = NSAlert()
            a.messageText = "This Mac can't show remote screens"
            a.informativeText = "Glide needs Metal graphics."
            a.runModal()
            return
        }
        let c = SessionController(pc: pc, renderer: renderer)
        open[pc.id] = c
        PCStore.shared.active.insert(pc.id)
        c.showWindow(nil)
        if pc.startFullScreen { c.window?.toggleFullScreen(nil) }
        c.start()
    }

    static var current: SessionController? {
        NSApp.keyWindow?.windowController as? SessionController ?? NSApp.mainWindow?.windowController as? SessionController
    }

    private init(pc: PC, renderer: Renderer) {
        self.pc = pc
        pcID = pc.id
        self.renderer = renderer
        sessionView = SessionView(renderer: renderer)
        clipboard = ClipboardSync(mode: pc.clipboard)
        overlayHost = NSHostingView(rootView: SessionOverlay(model: overlay))

        let screen = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        var w = min(screen.width * 0.8, 1600)
        var h = w * 9 / 16
        if h > screen.height * 0.85 {
            h = screen.height * 0.85
            w = h * 16 / 9
        }
        let rect = NSRect(x: screen.midX - w / 2, y: screen.midY - h / 2, width: w, height: h)
        let win = NSWindow(contentRect: rect, styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        win.title = pc.displayName
        win.collectionBehavior = [.fullScreenPrimary, .managed]
        win.backgroundColor = .black
        win.tabbingMode = .disallowed
        win.minSize = NSSize(width: 480, height: 270)
        win.isReleasedWhenClosed = false
        win.animationBehavior = .documentWindow

        let container = NSView(frame: NSRect(origin: .zero, size: rect.size))
        container.wantsLayer = true
        sessionView.frame = container.bounds
        sessionView.autoresizingMask = [.width, .height]
        overlayHost.frame = container.bounds
        overlayHost.autoresizingMask = [.width, .height]
        container.addSubview(sessionView)
        container.addSubview(overlayHost)
        win.contentView = container

        super.init(window: win)
        win.delegate = self
    }

    required init?(coder: NSCoder) { fatalError() }

    private func start() {
        decoder.onFrame = { [weak self] frame in
            guard let self else { return }
            self.counterLock.lock()
            self.decodedFrames += 1
            self.counterLock.unlock()
            self.renderer.submit(frame)
            let size = CGSize(width: CVPixelBufferGetWidth(frame.pixelBuffer), height: CVPixelBufferGetHeight(frame.pixelBuffer))
            if size != self.frameSize || !self.gotFrame {
                self.frameSize = size
                DispatchQueue.main.async { self.frameArrived(size) }
            }
        }
        decoder.onNeedKeyframe = { [weak self] in self?.session?.command(["keyframe": true]) }
        renderer.onPresented = { [weak self] _, ms in
            guard let self else { return }
            self.displayLatency.add(ms)
            self.counterLock.lock()
            self.presentedFrames += 1
            self.counterLock.unlock()
        }
        sessionView.onSAS = { [weak self] in self?.session?.command(["sas": true]) }
        sessionView.onBeforePaste = { [weak self] proceed in
            self?.clipboard.flushBeforePaste(proceed) ?? false
        }
        clipboard.sendItems = { [weak self] items in self?.session?.sendClipboard(items) }

        overlay.onCancel = { [weak self] in self?.window?.close() }
        overlay.onPassword = { [weak self] pw in self?.session?.password(pw) }
        overlay.onRetry = { [weak self] in self?.retry() }
        overlay.onTrustNewIdentity = { [weak self] in
            guard let self else { return }
            PCStore.shared.update(self.pcID) { $0.pinnedKey = nil }
            self.pc.pinnedKey = nil
            self.retry()
        }

        sessionView.keyboard.mode = Prefs.keyboardMode
        sessionView.swapButtons = pc.swapMouseButtons
        keyboardObserver = NotificationCenter.default.addObserver(forName: .glideKeyboardModeChanged, object: nil, queue: .main) { [weak self] _ in
            self?.sessionView.releaseKeys()
            self?.sessionView.keyboard.mode = Prefs.keyboardMode
        }
        activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .latencyCritical], reason: "Remote session")
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            self?.decoder.reset()
            if case .reconnecting = self?.overlay.phase {
                self?.reconnectTimer?.fire()
            }
        }
        connect()
    }

    /// The screen's own rate (120 on ProMotion), so motion is as smooth as
    /// this Mac can show it.
    private var maxFps: Int {
        let screen = window?.screen ?? NSScreen.main
        return min(120, max(30, screen?.maximumFramesPerSecond ?? 60))
    }

    private func config() -> [String: Any] {
        let v = ProcessInfo.processInfo.operatingSystemVersion
        var codecs = ["H264"]
        if Prefs.preferHEVC && VideoDecoder.hevcSupported { codecs.insert("Hevc", at: 0) }
        var cfg: [String: Any] = [
            "relay": Prefs.relay,
            "host_id": pc.hostID,
            "identity": Prefs.identity,
            "name": Prefs.deviceName,
            "os": "macOS \(v.majorVersion).\(v.minorVersion)",
            "max_fps": maxFps,
            "codecs": codecs,
            "sound": pc.sound.wire,
            "clipboard": pc.clipboard.wire,
            "max_bitrate_kbps": Prefs.maxBitrateKbps,
            "full_range": true,
            "direct": Prefs.allowDirect,
        ]
        if let k = pc.pinnedKey { cfg["pinned_host_key"] = k }
        if let d = pc.display { cfg["display"] = d }
        if pc.resolution == .matchMac, let fit = fitSpec(fullScreen: pc.startFullScreen || window?.styleMask.contains(.fullScreen) == true) {
            cfg["resolution"] = [Int(fit.size.width), Int(fit.size.height)]
            cfg["scale_percent"] = fit.scalePercent
            lastFit = fit
        }
        return cfg
    }

    private func connect() {
        session?.close()
        session = nil
        gotFrame = false
        stats.connected = false
        let s = RemoteSession(config: config(), delegate: self)
        session = s
        sessionView.session = s
    }

    private func retry() {
        reconnectTimer?.invalidate()
        reconnectAttempt = 0
        overlay.phase = .connecting("Connecting…")
        showOverlay()
        connect()
    }

    // MARK: Overlay

    private func showOverlay() {
        overlayHost.isHidden = false
        sessionView.inputEnabled = false
    }

    private func hideOverlay() {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { [weak self] in
            guard let self, self.overlay.phase == .connected else { return }
            self.overlayHost.isHidden = true
        }
    }

    private func frameArrived(_ size: CGSize) {
        sessionView.videoSize = size
        // Matching the Mac, the PC follows the window; otherwise the window
        // takes the PC's shape.
        if pc.resolution != .matchMac, let win = window, win.contentAspectRatio != size {
            fitWindow(to: size)
        }
        guard !gotFrame else { return }
        gotFrame = true
        reconnectAttempt = 0
        overlay.hasPicture = true
        overlay.phase = .connected
        hideOverlay()
        sessionView.inputEnabled = true
        window?.makeFirstResponder(sessionView)
        sessionView.syncLockKeys()
        stats.connected = true
    }

    // MARK: Fitting the PC to this window

    /// The desktop pixel size and Windows DPI scale that fill this window at
    /// native Retina sharpness (200 % on 2× Retina screens, 100 % on 1× screens),
    /// keeping UI controls the exact same physical size as native Mac apps.
    private func fitSpec(fullScreen: Bool? = nil) -> FitSpec? {
        guard let win = window, let screen = win.screen ?? NSScreen.main else { return nil }
        var logical: CGSize
        if fullScreen ?? win.styleMask.contains(.fullScreen) {
            logical = screen.frame.size
            logical.height -= screen.safeAreaInsets.top
        } else {
            logical = sessionView.bounds.size
        }
        guard logical.width >= 1, logical.height >= 1 else { return nil }
        // Respect explicit low bandwidth caps by staying at 1× logical pixels.
        let lowCap = Prefs.maxBitrateKbps > 0 && Prefs.maxBitrateKbps <= 10_000
        var scale = lowCap ? 1.0 : max(1.0, screen.backingScaleFactor)
        var pxW = logical.width * scale
        var pxH = logical.height * scale
        // Keep within 4K hardware encoder ceilings (3840 × 2400) while preserving
        // physical UI proportions by scaling Windows DPI proportionally.
        let capRatio = min(1.0, 3840.0 / pxW, 2400.0 / pxH)
        if capRatio < 1.0 {
            pxW *= capRatio
            pxH *= capRatio
            scale *= capRatio
        }
        // Windows needs at least 640 × 480; keep the window's shape. Video sizes
        // are even: round up, so an odd pixel is cropped rather than left black.
        let grow = max(1.0, 640.0 / pxW, 480.0 / pxH)
        let even = { (v: CGFloat) in CGFloat((Int(v.rounded()) + 1) / 2 * 2) }
        let size = CGSize(width: even(pxW * grow), height: even(pxH * grow))
        let scalePercent = max(100, Int((scale * 100.0).rounded()))
        return FitSpec(size: size, scalePercent: scalePercent, maxFps: maxFps)
    }

    /// Asks the PC for the size, DPI scale and refresh rate that fill this window, once it settles.
    private func sendFit(after delay: TimeInterval = 0, force: Bool = false) {
        fitWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, let session = self.session, self.connectedOnce else { return }
            if self.pc.resolution == .matchMac {
                guard let fit = self.fitSpec() else { return }
                guard force || fit != self.lastFit else { return }
                self.lastFit = fit
                session.command([
                    "configure_stream": [
                        "resolution": [Int(fit.size.width), Int(fit.size.height)],
                        "scale_percent": fit.scalePercent,
                        "max_fps": fit.maxFps,
                        "full_range": true,
                    ]
                ])
            } else {
                let fps = self.maxFps
                guard force || self.lastFit?.maxFps != fps else { return }
                self.lastFit = FitSpec(size: .zero, scalePercent: 0, maxFps: fps)
                session.command([
                    "configure_stream": [
                        "scale_percent": 0,
                        "max_fps": fps,
                        "full_range": true,
                    ]
                ])
            }
        }
        fitWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
    }

    func windowDidEnterFullScreen(_ notification: Notification) { sendFit(after: 0.1) }
    func windowDidExitFullScreen(_ notification: Notification) { sendFit(after: 0.1) }
    func windowDidEndLiveResize(_ notification: Notification) { sendFit(after: 0.2) }
    func windowDidChangeScreen(_ notification: Notification) { sendFit(after: 0.3) }
    func windowDidChangeBackingProperties(_ notification: Notification) { sendFit(after: 0.2) }
    func windowDidChangeOcclusionState(_ notification: Notification) {
        let visible = window?.occlusionState.contains(.visible) ?? true
        renderer.setOccluded(!visible && !TestMode.active)
    }
    func windowDidResize(_ notification: Notification) {
        if window?.inLiveResize == false { sendFit(after: 0.5) }
    }

    private func fitWindow(to size: CGSize) {
        guard let win = window, size.width > 0, size.height > 0 else { return }
        win.contentAspectRatio = size
        guard !win.styleMask.contains(.fullScreen) else { return }
        let vis = (win.screen ?? NSScreen.main)?.visibleFrame ?? win.frame
        let current = win.contentRect(forFrameRect: win.frame)
        var w = current.width
        var h = w * size.height / size.width
        let titlebar = win.frame.height - current.height
        let maxW = vis.width * 0.94, maxH = vis.height * 0.94 - titlebar
        if h > maxH { h = maxH; w = h * size.width / size.height }
        if w > maxW { w = maxW; h = w * size.height / size.width }
        var frame = win.frameRect(forContentRect: NSRect(x: 0, y: 0, width: w.rounded(), height: h.rounded()))
        frame.origin = NSPoint(x: win.frame.midX - frame.width / 2, y: win.frame.maxY - frame.height)
        frame.origin.x = min(max(frame.origin.x, vis.minX), vis.maxX - frame.width)
        frame.origin.y = min(max(frame.origin.y, vis.minY), vis.maxY - frame.height)
        win.setFrame(frame, display: true, animate: win.isVisible && gotFrame)
    }

    // MARK: RemoteSessionDelegate

    func sessionStatus(stage: String, wrong: Bool) {
        if stage == "need_password" {
            if let pw = TestMode.password, !wrong {
                session?.password(pw)
                return
            }
            overlay.phase = .password(wrong: wrong)
            showOverlay()
            NSApp.requestUserAttention(.informationalRequest)
            return
        }
        if case .reconnecting = overlay.phase { return }
        switch stage {
        case "reaching": overlay.phase = .connecting("Reaching the PC…")
        case "securing": overlay.phase = .connecting("Securing the connection…")
        case "pairing": overlay.phase = .connecting("Pairing with the PC…")
        default: break
        }
    }

    func sessionConnected(_ e: ConnectedEvent) {
        connectedOnce = true
        PCStore.shared.update(pcID) {
            $0.pinnedKey = e.host_key
            $0.hostName = e.host.name
            $0.lastConnected = Date()
        }
        if let updated = PCStore.shared.pc(pcID) { pc = updated }
        window?.title = pc.displayName
        if case .reconnecting = overlay.phase {} else { overlay.phase = .connecting("Starting the session…") }
        autoUnlockUntil = Date().addingTimeInterval(10)
        apply(e.host)
        // PCs before 1.0.3 only fit when asked after connecting.
        if e.host.version.compare("1.0.3", options: .numeric) == .orderedAscending {
            sendFit(after: 0.3, force: true)
        }
        clipboard.mode = pc.clipboard
        clipboard.start()
        if pc.sound == .onThisMac { session?.startAudio() }
    }

    func sessionHostInfo(_ info: HostInfo) {
        apply(info)
    }

    /// Numbers from the last session (no picture, no typed text), kept in
    /// Application Support/Glide/last-session.json to look into a problem later.
    private let report = SessionReport()

    private func writeReport() {
        let d = hostInfo?.activeDisplay
        report.write([
            "app": Bundle.main.shortVersion,
            "pc_version": hostInfo?.version ?? "",
            "pc_os": hostInfo?.os ?? "",
            "path": stats.path.title,
            "encoder": stats.encoder,
            "picture": stats.resolution,
            "asked": lastFit.map { "\(Int($0.size.width)) × \(Int($0.size.height)) (\($0.scalePercent) %)" } ?? "the PC's own size",
            "pc_screen": d.map { "\($0.name), \($0.width) × \($0.height), \($0.refresh_hz) Hz, \($0.scale_percent) %" } ?? "",
            "mac_screen_hz": maxFps,
        ])
    }

    private func apply(_ info: HostInfo) {
        hostInfo = info
        if desktopHistory.last != info.desktop { desktopHistory.append(info.desktop) }
        if SessionFocus.shared.controller === self { publishFocus() }
        if let d = info.activeDisplay {
            stats.resolution = "\(d.width) × \(d.height)"
            if pc.display != d.id {
                pc.display = d.id
                PCStore.shared.update(pcID) { $0.display = d.id }
            }
        }
        if info.isLocked, Date() < autoUnlockUntil, let secret = PCStore.shared.unlockSecret(pcID) {
            autoUnlockUntil = .distantPast
            session?.command(["unlock": secret])
        }
    }

    func sessionClipboard(_ event: ClipboardEvent) {
        clipboard.applyRemote(event)
    }

    func sessionStats(_ s: ClientStats) {
        report.add(s)
        if report.due { writeReport() }
        if s.fps > 0 { testLatencies.append(Double(s.latency_ms)) }
        stats.path = PathKind(s.path)
        stats.rttMs = Double(s.rtt_ms)
        stats.latencyMs = Double(s.latency_ms) + (displayLatency.current ?? 0)
        stats.fps = Double(s.fps)
        stats.kbps = Int(s.kbps)
        if let h = s.host {
            stats.encoder = h.encoder
            stats.resolution = "\(h.width) × \(h.height)"
        }
    }

    func sessionPath(_ path: PathKind) {
        stats.path = path
    }

    func sessionEnded(_ error: SessionError) {
        lastError = error
        writeReport()
        report.reconnects += error.code == "cancelled" ? 0 : 1
        guard !closing else { return }
        sessionView.inputEnabled = false
        sessionView.session = nil
        clipboard.stop()
        session?.close()
        session = nil
        stats.connected = false
        if error.code == "cancelled" { return }
        if connectedOnce && error.isTransient && pc.reconnect && reconnectAttempt < maxAttempts {
            reconnectAttempt += 1
            overlay.phase = .reconnecting(attempt: reconnectAttempt, of: maxAttempts)
            showOverlay()
            let delay = reconnectAttempt == 1 ? 0.3 : min(Double(reconnectAttempt), 5)
            reconnectTimer = Timer.scheduledTimer(withTimeInterval: delay, repeats: false) { [weak self] _ in self?.connect() }
        } else {
            overlay.phase = .failed(error)
            showOverlay()
        }
    }

    func sessionVideo(_ info: GlideVideoInfo, _ data: UnsafeBufferPointer<UInt8>) {
        decoder.submit(info, data)
    }

    func sessionCursor(id: UInt64, visible: Bool, image: CursorImage?) {
        sessionView.updateCursor(id: id, visible: visible, image: image)
    }


    // MARK: Window

    func windowDidBecomeKey(_ notification: Notification) {
        publishFocus()
        if sessionView.inputEnabled {
            window?.makeFirstResponder(sessionView)
            sessionView.syncLockKeys()
        }
        clipboard.poll()
    }

    func windowDidResignKey(_ notification: Notification) {
        sessionView.releaseKeys()
        DispatchQueue.main.async {
            if SessionFocus.shared.controller === self, SessionController.current !== self {
                SessionFocus.shared.controller = nil
            }
        }
    }

    private func publishFocus() {
        let f = SessionFocus.shared
        f.controller = self
        f.displays = hostInfo?.displays ?? []
        f.activeDisplay = hostInfo?.active_display ?? 0
        f.matchResolution = pc.resolution == .matchMac
    }

    func select(display id: UInt32) {
        session?.command(["select_display": id])
    }

    func windowWillClose(_ notification: Notification) {
        closing = true
        saveThumbnail()
        reconnectTimer?.invalidate()
        clipboard.stop()
        session?.disconnect()
        session?.close()
        session = nil
        decoder.shutdown()
        renderer.stop()
        if let a = activity { ProcessInfo.processInfo.endActivity(a) }
        if let o = wakeObserver { NSWorkspace.shared.notificationCenter.removeObserver(o) }
        if let o = keyboardObserver { NotificationCenter.default.removeObserver(o) }
        if SessionFocus.shared.controller === self { SessionFocus.shared.controller = nil }
        ConnectionInfoPanel.close(for: self)
        SessionController.open[pcID] = nil
        PCStore.shared.active.remove(pcID)
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { AppDelegate.shared?.installIfIdle() }
    }

    private func saveThumbnail() {
        guard gotFrame || overlay.hasPicture, let pb = renderer.latestPixelBuffer else { return }
        let id = pcID
        DispatchQueue.global(qos: .utility).async {
            let ci = CIImage(cvPixelBuffer: pb)
            let scale = 640 / max(ci.extent.width, 1)
            let scaled = ci.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
            if let cg = CIContext().createCGImage(scaled, from: scaled.extent, format: .RGBA8, colorSpace: CGColorSpace(name: CGColorSpace.sRGB)) {
                PCStore.shared.saveThumbnail(id, cg)
            }
        }
    }

    /// Test runs: left click at a pixel of the PC's screen.
    func testResize(width: Double, height: Double) {
        guard let win = window, !win.styleMask.contains(.fullScreen) else { return }
        var frame = win.frameRect(forContentRect: NSRect(x: 0, y: 0, width: width, height: height))
        frame.origin = NSPoint(x: win.frame.minX, y: win.frame.maxY - frame.height)
        win.setFrame(frame, display: true)
        windowDidEndLiveResize(Notification(name: NSWindow.didEndLiveResizeNotification, object: win))
    }

    func testClick(x: Double, y: Double) {
        guard frameSize.width > 0, frameSize.height > 0 else { return }
        let nx = UInt16(min(65535, max(0, x / frameSize.width * 65535)))
        let ny = UInt16(min(65535, max(0, y / frameSize.height * 65535)))
        session?.mouseMove(x: nx, y: ny)
        session?.mouseButton(0, down: true, x: nx, y: ny)
        session?.mouseButton(0, down: false, x: nx, y: ny)
    }

    /// Test runs: types lowercase text through the keyboard mapper, then ⌘S.
    func testType(_ text: String, done: @escaping (Int) -> Void) {
        let codes: [Character: Int] = [
            "a": kVK_ANSI_A, "b": kVK_ANSI_B, "c": kVK_ANSI_C, "d": kVK_ANSI_D, "e": kVK_ANSI_E, "f": kVK_ANSI_F,
            "g": kVK_ANSI_G, "h": kVK_ANSI_H, "i": kVK_ANSI_I, "j": kVK_ANSI_J, "k": kVK_ANSI_K, "l": kVK_ANSI_L,
            "m": kVK_ANSI_M, "n": kVK_ANSI_N, "o": kVK_ANSI_O, "p": kVK_ANSI_P, "q": kVK_ANSI_Q, "r": kVK_ANSI_R,
            "s": kVK_ANSI_S, "t": kVK_ANSI_T, "u": kVK_ANSI_U, "v": kVK_ANSI_V, "w": kVK_ANSI_W, "x": kVK_ANSI_X,
            "y": kVK_ANSI_Y, "z": kVK_ANSI_Z, "0": kVK_ANSI_0, "1": kVK_ANSI_1, "2": kVK_ANSI_2, "3": kVK_ANSI_3,
            "4": kVK_ANSI_4, "5": kVK_ANSI_5, "6": kVK_ANSI_6, "7": kVK_ANSI_7, "8": kVK_ANSI_8, "9": kVK_ANSI_9,
            " ": kVK_Space, "\n": kVK_Return,
        ]
        func event(_ type: NSEvent.EventType, _ code: Int, _ chars: String, _ flags: NSEvent.ModifierFlags = []) -> NSEvent? {
            if type == .flagsChanged {
                return NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: ProcessInfo.processInfo.systemUptime,
                                        windowNumber: 0, context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: UInt16(code))
            }
            return NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: ProcessInfo.processInfo.systemUptime,
                                    windowNumber: 0, context: nil, characters: chars, charactersIgnoringModifiers: chars, isARepeat: false, keyCode: UInt16(code))
        }
        var events: [NSEvent] = []
        for ch in text {
            guard let code = codes[ch] else { continue }
            let c = ch == "\n" ? "\r" : String(ch)
            if let d = event(.keyDown, code, c), let u = event(.keyUp, code, c) { events += [d, u] }
        }
        // ⌘S: in Mac shortcut mode this reaches the PC as Ctrl+S.
        if let a = event(.flagsChanged, kVK_Command, "", .command), let d = event(.keyDown, kVK_ANSI_S, "s", .command),
           let u = event(.keyUp, kVK_ANSI_S, "s", .command), let b = event(.flagsChanged, kVK_Command, "") {
            events += [a, d, u, b]
        }
        func step(_ i: Int) {
            guard i < events.count else { return done(events.count) }
            sessionView.testKey(events[i])
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.03) { step(i + 1) }
        }
        step(0)
    }

    /// Writes the newest decoded frame as a PNG (test runs).
    @discardableResult
    func saveFrame(to path: String) -> Bool {
        guard let pb = renderer.latestPixelBuffer else { return false }
        let ci = CIImage(cvPixelBuffer: pb)
        guard let cg = CIContext().createCGImage(ci, from: ci.extent, format: .RGBA8, colorSpace: CGColorSpace(name: CGColorSpace.sRGB)) else { return false }
        let rep = NSBitmapImageRep(cgImage: cg)
        guard let png = rep.representation(using: .png, properties: [:]) else { return false }
        return (try? png.write(to: URL(fileURLWithPath: path))) != nil
    }

    func testReport() -> String {
        counterLock.lock()
        defer { counterLock.unlock() }
        let display = displayLatency.current.map { String(format: "%.1f", $0) } ?? "-"
        return "TEST decoded=\(decodedFrames) drawn=\(renderer.drawnFrames) nodrawable=\(renderer.skippedNoDrawable) superseded=\(renderer.supersededFrames) stage_ms=\(String(format: "%.1f/%.1f/%.1f", renderer.stageSums.decode / Double(max(1, renderer.drawnFrames)), renderer.stageSums.wait / Double(max(1, renderer.drawnFrames)), renderer.stageSums.encode / Double(max(1, renderer.drawnFrames)))) presented=\(presentedFrames) visible=\(window?.occlusionState.contains(.visible) ?? false) display_ms=\(display) latency_ms=\(String(format: "%.1f", stats.latencyMs)) rtt_ms=\(String(format: "%.1f", stats.rttMs)) fps=\(String(format: "%.1f", stats.fps)) path=\(stats.path) video=\(Int(frameSize.width))x\(Int(frameSize.height)) view=\(Int(sessionView.bounds.width))x\(Int(sessionView.bounds.height)) fullscreen=\(window?.styleMask.contains(.fullScreen) ?? false) connected=\(stats.connected) audio_packets=\(session?.audioStats.packets ?? 0) audio_played_ms=\((session?.audioStats.played_frames ?? 0) / 48) audio_underruns=\(session?.audioStats.underruns ?? 0) desktop=\(desktopHistory.joined(separator: ">")) latency_median_ms=\(testLatencies.isEmpty ? "-" : String(format: "%.1f", testLatencies.sorted()[testLatencies.count / 2])) error=\(lastError?.code ?? "none")"
    }

    // MARK: Session menu

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        let live = session != nil && gotFrame
        switch item.action {
        case #selector(sendCtrlAltDel(_:)), #selector(refreshScreen(_:)):
            return live
        case #selector(unlockPC(_:)):
            return live
        case #selector(toggleMatchResolution(_:)):
            item.state = pc.resolution == .matchMac ? .on : .off
            return live
        default:
            return true
        }
    }

    @objc func sendCtrlAltDel(_ sender: Any?) {
        session?.command(["sas": true])
    }

    @objc func refreshScreen(_ sender: Any?) {
        decoder.reset()
        session?.command(["keyframe": true])
    }

    @objc func toggleMatchResolution(_ sender: Any?) {
        guard let d = hostInfo?.activeDisplay else { return }
        if pc.resolution == .matchMac {
            pc.resolution = .keep
            lastFit = nil
            session?.command(["restore_resolution": d.id])
        } else {
            pc.resolution = .matchMac
            // The window stops following the PC's shape.
            window?.contentResizeIncrements = NSSize(width: 1, height: 1)
            sendFit(force: true)
        }
        let mode = pc.resolution
        PCStore.shared.update(pcID) { $0.resolution = mode }
        SessionFocus.shared.matchResolution = mode == .matchMac
    }

    @objc func unlockPC(_ sender: Any?) {
        if let secret = PCStore.shared.unlockSecret(pcID) {
            session?.command(["unlock": secret])
            return
        }
        guard let win = window else { return }
        let a = NSAlert()
        a.messageText = "Unlock \(pc.displayName)"
        a.informativeText = "Enter the PIN or password you use to sign in to Windows."
        let field = NSSecureTextField(frame: NSRect(x: 0, y: 0, width: 260, height: 24))
        let remember = NSButton(checkboxWithTitle: "Remember on this Mac", target: nil, action: nil)
        remember.state = .on
        let stack = NSStackView(views: [field, remember])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 8
        stack.frame = NSRect(x: 0, y: 0, width: 260, height: 54)
        a.accessoryView = stack
        a.addButton(withTitle: "Unlock")
        a.addButton(withTitle: "Cancel")
        a.window.initialFirstResponder = field
        a.beginSheetModal(for: win) { [weak self] resp in
            guard let self, resp == .alertFirstButtonReturn, !field.stringValue.isEmpty else { return }
            if remember.state == .on { PCStore.shared.setUnlockSecret(self.pcID, field.stringValue) }
            self.session?.command(["unlock": field.stringValue])
            self.window?.makeFirstResponder(self.sessionView)
        }
    }

    @objc func showConnectionInfo(_ sender: Any?) {
        ConnectionInfoPanel.toggle(for: self)
    }

    @objc func disconnectSession(_ sender: Any?) {
        window?.close()
    }
}
