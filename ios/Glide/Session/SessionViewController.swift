import GameController
import GlideCore
import SwiftUI
import UIKit

/// One session, full screen: connecting and reconnecting, the picture, sound,
/// the clipboard and the session's menu. What touches and keys do is in SessionInput.
final class SessionViewController: UIViewController, RemoteSessionDelegate {
    private(set) static weak var current: SessionViewController?

    let pcID: UUID
    private(set) var pc: PC
    private(set) var session: RemoteSession?
    let renderer: Renderer
    let sessionView: SessionView
    let control = ControlButton()
    let keyboard = KeyboardProxy()
    private(set) lazy var input = SessionInput(self)
    private let decoder = VideoDecoder()
    private let overlay: SessionOverlayModel
    private var overlayHost: UIHostingController<SessionOverlay>!

    /// The PC's operating system: which keys the bar shows, what ⌘ does.
    private(set) var platform: HostPlatform
    var inputMode = Prefs.inputMode {
        didSet { input.setMode(inputMode) }
    }
    /// Input reaches the PC: a picture is up and nothing covers it.
    private(set) var inputEnabled = false {
        didSet { if inputEnabled != oldValue { setNeedsUpdateOfPrefersPointerLocked() } }
    }

    private let maxFps: Int
    private var started = false
    private var connectedOnce = false
    private var gotFrame = false
    private var frameSize = CGSize.zero
    private var reconnectAttempt = 0
    private let maxAttempts = 20
    /// Until when a locked PC is signed in to by itself: just after connecting.
    private var autoSignInUntil = Date.distantPast
    /// This session asked for the Windows sign-in once already.
    private var askedSignIn = false
    private var reconnectTimer: Timer?
    private var closing = false
    /// Put away while the app is in the background; connects again on return.
    private var suspended = false
    private var lastError: SessionError?
    private var lastFit: FitSpec?
    private var fitWork: DispatchWorkItem?
    private var observers: [NSObjectProtocol] = []
    private(set) var stats = (path: PathKind.relay, rttMs: 0.0, latencyMs: 0.0, fps: 0.0, encoder: "")
    // Test runs: what was decoded and shown, for the figures they print.
    private let counterLock = NSLock()
    private var decodedFrames = 0
    private var presentedFrames = 0
    private var presentSum = 0.0

    // MARK: Opening

    /// Presents a session with `pc` over whatever is on screen.
    static func open(_ pc: PC) {
        guard current == nil,
              let scene = UIApplication.shared.connectedScenes.compactMap({ $0 as? UIWindowScene }).first,
              let window = scene.windows.first(where: \.isKeyWindow) ?? scene.windows.first,
              var top = window.rootViewController else { return }
        while let next = top.presentedViewController { top = next }
        let fps = min(120, max(30, TestHooks.maxFps ?? scene.screen.maximumFramesPerSecond))
        guard let renderer = Renderer(maxFps: fps) else { return }
        let vc = SessionViewController(pc: pc, renderer: renderer, maxFps: fps)
        current = vc
        PCStore.shared.active = pc.id
        top.present(vc, animated: true)
    }

    private init(pc: PC, renderer: Renderer, maxFps: Int) {
        self.pc = pc
        pcID = pc.id
        self.renderer = renderer
        self.maxFps = maxFps
        platform = TestHooks.platform ?? pc.platform
        sessionView = SessionView(renderer: renderer)
        overlay = SessionOverlayModel(pcName: pc.displayName)
        super.init(nibName: nil, bundle: nil)
        modalPresentationStyle = .fullScreen
        modalTransitionStyle = .crossDissolve
    }

    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        view = sessionView
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        keyboard.frame = CGRect(x: 0, y: 0, width: 1, height: 1)
        keyboard.alpha = 0
        keyboard.target = input
        view.addSubview(keyboard)
        control.isHidden = true
        control.title = { [weak self] in self?.pc.displayName ?? "" }
        control.subtitle = { [weak self] in
            guard let self, self.stats.rttMs > 0 else { return nil }
            return "\(self.stats.path.title) · \(Int(self.stats.rttMs.rounded())) ms"
        }
        control.items = { [weak self] in self?.menuItems() ?? [] }
        control.menuShown = { [weak self] shown in
            guard let self, !self.closing else { return }
            // While this controller takes the hardware keys, an open menu
            // would bring up the iPhone's keyboard: let go meanwhile.
            if shown {
                if self.isFirstResponder { self.resignFirstResponder() }
            } else if !self.keyboard.isFirstResponder {
                self.becomeFirstResponder()
            }
        }
        view.addSubview(control)

        overlayHost = UIHostingController(rootView: SessionOverlay(model: overlay))
        overlayHost.view.backgroundColor = .clear
        addChild(overlayHost)
        overlayHost.view.frame = view.bounds
        overlayHost.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(overlayHost.view)
        overlayHost.didMove(toParent: self)

        pasteConfiguration = UIPasteConfiguration(acceptableTypeIdentifiers: Clipboard.acceptedTypes)
        sessionView.onLayout = { [weak self] in self?.layoutChanged() }
        input.install()
        applyPlatform()
        TestHooks.attach(self)
    }

    override func viewIsAppearing(_ animated: Bool) {
        super.viewIsAppearing(animated)
        // Now the view has its size, so the first connection asks for the right desktop.
        guard !started else { return }
        started = true
        start()
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        // On a fast network the keyboard can already be up.
        if !keyboard.isFirstResponder { becomeFirstResponder() }
    }

    override var prefersStatusBarHidden: Bool { true }
    override var prefersHomeIndicatorAutoHidden: Bool { true }
    override var preferredScreenEdgesDeferringSystemGestures: UIRectEdge { .all }
    override var prefersPointerLocked: Bool { inputEnabled && GCMouse.current != nil }
    override var canBecomeFirstResponder: Bool { true }

    private func start() {
        decoder.onFrame = { [weak self] frame in
            guard let self else { return }
            self.counterLock.lock()
            self.decodedFrames += 1
            self.counterLock.unlock()
            self.renderer.submit(frame)
            let size = CGSize(width: CVPixelBufferGetWidth(frame.pixelBuffer), height: CVPixelBufferGetHeight(frame.pixelBuffer))
            DispatchQueue.main.async {
                if size != self.frameSize || !self.gotFrame { self.frameArrived(size) }
            }
        }
        decoder.onNeedKeyframe = { [weak self] in
            DispatchQueue.main.async { self?.session?.command(["keyframe": true]) }
        }
        renderer.onPresented = { [weak self] _, ms in
            guard let self else { return }
            self.counterLock.lock()
            self.presentedFrames += 1
            self.presentSum += ms
            self.counterLock.unlock()
        }

        overlay.onCancel = { [weak self] in self?.close() }
        overlay.onPassword = { [weak self] pw in
            guard let self else { return }
            self.session?.password(pw)
            if !TestHooks.sampleData { PCStore.shared.setPassword(self.pcID, pw) }
        }
        overlay.onRetry = { [weak self] in self?.retry() }
        overlay.onTrustNewIdentity = { [weak self] in
            guard let self else { return }
            PCStore.shared.update(self.pcID) { $0.pinnedKey = nil }
            self.pc.pinnedKey = nil
            self.retry()
        }

        let center = NotificationCenter.default
        observers = [
            center.addObserver(forName: UIApplication.didEnterBackgroundNotification, object: nil, queue: .main) { [weak self] _ in self?.suspend() },
            center.addObserver(forName: UIApplication.willEnterForegroundNotification, object: nil, queue: .main) { [weak self] _ in self?.resume() },
            center.addObserver(forName: UIApplication.willResignActiveNotification, object: nil, queue: .main) { [weak self] _ in self?.input.releaseAll() },
        ]
        connect()
    }

    private func config() -> [String: Any] {
        var codecs = ["H264"]
        if Prefs.preferHEVC && VideoDecoder.hevcSupported { codecs.insert("Hevc", at: 0) }
        var cfg: [String: Any] = [
            "relay": Prefs.relay,
            "host_id": pc.hostID,
            "identity": Prefs.identity,
            "name": Prefs.deviceName,
            "os": Device.os,
            "max_fps": maxFps,
            "codecs": codecs,
            "sound": Prefs.sound.wire,
            "clipboard": Prefs.clipboard.wire,
            "max_bitrate_kbps": 0,
            "full_range": true,
            "direct": Prefs.allowDirect,
        ]
        if let k = pc.pinnedKey { cfg["pinned_host_key"] = k }
        if let d = pc.display { cfg["display"] = d }
        let fit = fitSpec()
        if let fit {
            cfg["resolution"] = [Int(fit.size.width), Int(fit.size.height)]
            cfg["scale_percent"] = fit.scalePercent
        }
        lastFit = fit
        return cfg
    }

    private func connect() {
        session?.close()
        session = nil
        gotFrame = false
        inputEnabled = false
        session = RemoteSession(config: config(), delegate: self)
    }

    private func retry() {
        reconnectTimer?.invalidate()
        reconnectAttempt = 0
        overlay.phase = .connecting("Connecting…")
        showOverlay()
        connect()
    }

    /// Disconnect, from the menu or the overlay.
    func close() {
        guard !closing else { return }
        closing = true
        reconnectTimer?.invalidate()
        fitWork?.cancel()
        _ = keyboard.resignFirstResponder()
        input.releaseAll()
        session?.disconnect()
        session?.close()
        session = nil
        inputEnabled = false
        decoder.shutdown()
        renderer.stop()
        observers.forEach(NotificationCenter.default.removeObserver)
        observers = []
        PCStore.shared.active = nil
        dismiss(animated: true) {
            if SessionViewController.current === self { SessionViewController.current = nil }
        }
    }

    // MARK: Background

    /// iOS stops apps in the background: end the session cleanly, so the PC
    /// is free (and can update), and connect again on return.
    private func suspend() {
        guard !closing, !suspended else { return }
        suspended = true
        reconnectTimer?.invalidate()
        input.releaseAll()
        renderer.setPaused(true)
        session?.disconnect()
        session?.close()
        session = nil
        decoder.reset()
        overlay.phase = .connecting("Connecting…")
        showOverlay()
    }

    private func resume() {
        guard !closing, suspended else { return }
        suspended = false
        renderer.setPaused(false)
        reconnectAttempt = 0
        connect()
    }

    // MARK: Overlay

    private func showOverlay() {
        overlayHost.view.isHidden = false
        inputEnabled = false
        control.isHidden = true
    }

    private func hideOverlay() {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { [weak self] in
            guard let self, self.overlay.phase == .connected else { return }
            self.overlayHost.view.isHidden = true
        }
    }

    private func frameArrived(_ size: CGSize) {
        frameSize = size
        var v = sessionView.viewport
        v.video = size
        sessionView.viewport = v
        layoutChanged()
        guard !gotFrame else { return }
        gotFrame = true
        reconnectAttempt = 0
        overlay.hasPicture = true
        overlay.phase = .connected
        hideOverlay()
        inputEnabled = true
        control.isHidden = false
        control.wake()
        if !keyboard.isFirstResponder { becomeFirstResponder() }
        TestHooks.connected(self)
    }

    // MARK: Fitting the PC to this screen

    private func fitSpec() -> FitSpec? {
        FitSpec.make(points: view.safeAreaLayoutGuide.layoutFrame.size, nativeScale: sessionView.nativeScale,
                     phone: traitCollection.userInterfaceIdiom == .phone, size: Prefs.desktopSize, maxFps: maxFps)
    }

    /// The view changed size (rotation, the keyboard, a new picture).
    private func layoutChanged() {
        control.place(in: sessionView.visibleArea)
        sendFit(after: 0.3)
    }

    /// Asks the PC for the desktop that fills this screen, once it settles.
    private func sendFit(after delay: TimeInterval = 0, force: Bool = false) {
        fitWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, let session = self.session, self.connectedOnce else { return }
            let fit = self.fitSpec()
            guard force || fit != self.lastFit else { return }
            self.lastFit = fit
            if let fit {
                session.command([
                    "configure_stream": [
                        "resolution": [Int(fit.size.width), Int(fit.size.height)],
                        "scale_percent": fit.scalePercent,
                        "max_fps": fit.maxFps,
                        "full_range": true,
                    ] as [String: Any],
                ])
            } else {
                session.command(["configure_stream": ["scale_percent": 0, "max_fps": self.maxFps, "full_range": true] as [String: Any]])
            }
        }
        fitWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
    }

    // MARK: The session's menu

    private func menuItems() -> [UIMenuElement] {
        let typing = keyboard.isFirstResponder
        let keyboardItem = UIAction(title: typing ? "Hide Keyboard" : "Show Keyboard",
                                    image: UIImage(systemName: typing ? "keyboard.chevron.compact.down" : "keyboard")) { [weak self] _ in
            self?.setKeyboard(!typing)
        }
        let modes = InputMode.allCases.map { m in
            UIAction(title: m.title, image: UIImage(systemName: m.symbol), state: m == inputMode ? .on : .off) { [weak self] _ in
                self?.inputMode = m
            }
        }
        var more: [UIMenuElement] = []
        if platform == .windows {
            more.append(UIAction(title: "Send Ctrl+Alt+Del", image: UIImage(systemName: "lock")) { [weak self] _ in
                self?.input.sendCtrlAltDel()
            })
            more.append(UIAction(title: "Unlock PC", image: UIImage(systemName: "lock.open")) { [weak self] _ in
                self?.unlockPC()
            })
        }
        if sessionView.viewport.zoom > 1.01 {
            more.append(UIAction(title: "Zoom to Fit", image: UIImage(systemName: "arrow.down.right.and.arrow.up.left")) { [weak self] _ in
                guard let self else { return }
                var v = self.sessionView.viewport
                v.reset()
                self.sessionView.viewport = v
            })
        }
        let disconnect = UIAction(title: "Disconnect", image: UIImage(systemName: "xmark"), attributes: .destructive) { [weak self] _ in
            self?.close()
        }
        return [
            keyboardItem,
            UIMenu(options: .displayInline, children: modes),
            UIMenu(options: .displayInline, children: more),
            disconnect,
        ]
    }

    func setKeyboard(_ shown: Bool) {
        if shown {
            keyboard.becomeFirstResponder()
        } else {
            _ = keyboard.resignFirstResponder()
        }
    }

    private func applyPlatform() {
        input.keys.platform = platform
        keyboard.bar.platform = platform
    }

    // MARK: Touches, keys and pasting (handled by SessionInput)

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        input.touchesBegan(touches, event)
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        input.touchesMoved(touches, event)
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        input.touchesEnded(touches, event, cancelled: false)
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        input.touchesEnded(touches, event, cancelled: true)
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !input.hardware(presses, down: true) { super.pressesBegan(presses, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !input.hardware(presses, down: false) { super.pressesEnded(presses, with: event) }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !input.hardware(presses, down: false) { super.pressesCancelled(presses, with: event) }
    }

    override func canPaste(_ itemProviders: [NSItemProvider]) -> Bool {
        input.canPaste
    }

    override func paste(itemProviders: [NSItemProvider]) {
        input.paste(itemProviders)
    }

    // MARK: RemoteSessionDelegate

    func sessionStatus(stage: String, wrong: Bool) {
        if stage == "need_password" {
            if !wrong, let pw = TestHooks.password ?? PCStore.shared.password(pcID) {
                session?.password(pw)
                overlay.phase = .connecting("Pairing with the PC…")
                return
            }
            overlay.phase = .password(wrong: wrong)
            showOverlay()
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
            $0.hostOS = e.host.os
            $0.lastConnected = Date()
        }
        pc.pinnedKey = e.host_key
        pc.hostName = e.host.name
        pc.hostOS = e.host.os
        if case .reconnecting = overlay.phase {} else { overlay.phase = .connecting("Starting the session…") }
        autoSignInUntil = Date().addingTimeInterval(10)
        apply(e.host)
        if Prefs.sound == .onThisDevice { session?.startAudio() }
        // PCs before 1.0.3 only fit when asked after connecting.
        if e.host.version.compare("1.0.3", options: .numeric) == .orderedAscending {
            sendFit(after: 0.3, force: true)
        }
    }

    func sessionHostInfo(_ info: HostInfo) {
        apply(info)
    }

    private func apply(_ info: HostInfo) {
        let p = TestHooks.platform ?? HostPlatform(os: info.os)
        if p != platform {
            platform = p
            applyPlatform()
        }
        if let d = info.activeDisplay, pc.display != d.id {
            pc.display = d.id
            PCStore.shared.update(pcID) { $0.display = d.id }
        }
        // Sign in to Windows on connecting: with the saved PIN or password,
        // or by asking for it once.
        if platform == .windows, info.needsSignIn, Date() < autoSignInUntil {
            autoSignInUntil = .distantPast
            if let secret = PCStore.shared.unlockSecret(pcID) {
                session?.command(["unlock": secret])
            } else if !askedSignIn {
                askedSignIn = true
                askSignIn(signedOut: info.desktop == "SignedOut")
            }
        }
    }

    private func unlockPC() {
        if let secret = PCStore.shared.unlockSecret(pcID) {
            session?.command(["unlock": secret])
        } else {
            askSignIn(signedOut: false)
        }
    }

    private func askSignIn(signedOut: Bool) {
        guard presentedViewController == nil else { return }
        let a = UIAlertController(title: signedOut ? "Sign in to \(pc.displayName)" : "Unlock \(pc.displayName)",
                                  message: "Enter the PIN or password you use to sign in to Windows. Glide remembers it on this \(Device.model).",
                                  preferredStyle: .alert)
        a.addTextField { f in
            f.isSecureTextEntry = true
            f.placeholder = "PIN or password"
            f.accessibilityIdentifier = "windows-sign-in"
        }
        a.addAction(UIAlertAction(title: "Cancel", style: .cancel))
        let ok = UIAlertAction(title: signedOut ? "Sign In" : "Unlock", style: .default) { [weak self, weak a] _ in
            guard let self, let secret = a?.textFields?.first?.text, !secret.isEmpty else { return }
            PCStore.shared.setUnlockSecret(self.pcID, secret)
            self.session?.command(["unlock": secret])
        }
        a.addAction(ok)
        a.preferredAction = ok
        present(a, animated: true)
    }

    func sessionClipboard(_ event: ClipboardEvent) {
        Clipboard.applyRemote(event, mode: Prefs.clipboard)
        TestHooks.record("clipboard " + event.items.map(\.kind).joined(separator: "+"))
    }

    func sessionStats(_ s: ClientStats) {
        stats.path = PathKind(s.path)
        stats.rttMs = Double(s.rtt_ms)
        stats.latencyMs = Double(s.latency_ms)
        stats.fps = Double(s.host?.fps ?? s.fps)
        stats.encoder = s.host?.encoder ?? ""
    }

    func sessionPath(_ path: PathKind) {
        stats.path = path
    }

    func sessionEnded(_ error: SessionError) {
        lastError = error
        guard !closing, !suspended else { return }
        input.releaseAll()
        inputEnabled = false
        session?.close()
        session = nil
        if error.code == "cancelled" { return }
        if connectedOnce && error.isTransient && reconnectAttempt < maxAttempts {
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
        sessionView.setCursor(id: id, visible: visible, image: image)
    }

    // MARK: Test runs

    /// Decode and display figures since the last call, for test runs.
    func takeFigures() -> String {
        counterLock.lock()
        let decoded = decodedFrames
        let presented = presentedFrames
        let present = presented > 0 ? presentSum / Double(presented) : 0
        decodedFrames = 0
        presentedFrames = 0
        presentSum = 0
        counterLock.unlock()
        let drawn = Double(max(1, renderer.drawnFrames))
        let sums = renderer.stageSums
        let audio = session?.audioStats ?? GlideAudioStats()
        let asked = lastFit.map { "\(Int($0.size.width))x\(Int($0.size.height))@\($0.scalePercent)%" } ?? "pc"
        #if targetEnvironment(simulator)
        let shown = "arrival_to_gpu_done_ms"
        #else
        let shown = "arrival_to_screen_ms"
        #endif
        return String(format: "decoded=%d presented=%d \(shown)=%.1f decode_ms=%.1f wait_ms=%.1f encode_ms=%.1f nodrawable=%d superseded=%d rtt_ms=%.1f latency_ms=%.1f host_fps=%.0f encoder=%@ video=%dx%d asked=%@ max_fps=%d audio_packets=%llu audio_frames=%llu underruns=%llu audio_buffer_ms=%.0f path=%@ error=%@",
                      decoded, presented, present, sums.decode / drawn, sums.wait / drawn, sums.encode / drawn,
                      renderer.skippedNoDrawable, renderer.supersededFrames, stats.rttMs, stats.latencyMs, stats.fps,
                      stats.encoder.isEmpty ? "-" : stats.encoder, Int(frameSize.width), Int(frameSize.height),
                      asked, maxFps, audio.packets, audio.played_frames, audio.underruns, audio.buffered_ms,
                      stats.path.title, lastError?.code ?? "none")
    }
}
