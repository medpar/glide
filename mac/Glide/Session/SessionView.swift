import AppKit
import Carbon.HIToolbox

/// The remote screen: Metal-backed video, mouse/keyboard capture and the
/// remote cursor drawn as the local (hardware) cursor.
final class SessionView: NSView {
    let renderer: Renderer
    let keyboard = KeyboardMapper()
    weak var session: RemoteSession?
    /// 0 for the main display; 1, 2… for the extra ones of "Use all monitors".
    var display: UInt32 = 0
    /// Remote frame size in pixels.
    var videoSize = CGSize(width: 1920, height: 1080) {
        didSet { if videoSize != oldValue { window?.invalidateCursorRects(for: self) } }
    }
    var inputEnabled = false {
        didSet {
            if !inputEnabled { releaseKeys() }
            window?.invalidateCursorRects(for: self)
            updateShortcutTap()
        }
    }
    var onSAS: (() -> Void)?
    /// Called before ⌘V / Ctrl+V so a brand-new Mac screenshot is flushed first.
    /// Returns true if the paste was deferred (caller should swallow this V event).
    var onBeforePaste: ((@escaping () -> Void) -> Bool)?

    private var swallowPasteUp = false

    private var cursorImages: [UInt64: CursorImage] = [:]
    private var cursors: [UInt64: NSCursor] = [:]
    private var cursorID: UInt64 = 0
    private var cursorVisible = true
    private var scrollX = 0.0
    private var scrollY = 0.0
    private var monitor: Any?
    private var windowObservers: [NSObjectProtocol] = []
    private let shortcutTap = ShortcutTap()
    private var lastCaps: Bool?
    private static let blankCursor = NSCursor(image: NSImage(size: NSSize(width: 1, height: 1)), hotSpot: .zero)

    init(renderer: Renderer) {
        self.renderer = renderer
        super.init(frame: NSRect(x: 0, y: 0, width: 960, height: 600))
        wantsLayer = true
        layerContentsRedrawPolicy = .never
    }

    required init?(coder: NSCoder) { fatalError() }

    override func makeBackingLayer() -> CALayer { renderer.layer }
    override var acceptsFirstResponder: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override var isOpaque: Bool { true }
    override var mouseDownCanMoveWindow: Bool { false }

    deinit {
        if let monitor { NSEvent.removeMonitor(monitor) }
        windowObservers.forEach(NotificationCenter.default.removeObserver)
    }

    // MARK: Geometry

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        updateDrawableSize()
        cursors.removeAll() // rebuilt at the new scale
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        renderer.layer.contentsScale = window?.backingScaleFactor ?? 2
        updateDrawableSize()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        renderer.layer.contentsScale = window?.backingScaleFactor ?? 2
        updateDrawableSize()
        installMonitor()
        observeWindow()
    }

    private func updateDrawableSize() {
        let scale = window?.backingScaleFactor ?? 2
        renderer.resize(CGSize(width: bounds.width * scale, height: bounds.height * scale))
    }

    /// The part of the view showing the remote screen (aspect fit), placed
    /// exactly as the renderer draws it (one to one on whole pixels when the
    /// PC matches the window).
    var videoRect: CGRect {
        let vw = max(videoSize.width, 1), vh = max(videoSize.height, 1)
        let px = window?.backingScaleFactor ?? 1
        let dw = bounds.width * px, dh = bounds.height * px
        let fit = PictureFit(video: CGSize(width: vw, height: vh), drawable: CGSize(width: dw, height: dh))
        let w = vw * fit.scale, h = vh * fit.scale
        return CGRect(x: fit.x / px, y: (dh - h - fit.top) / px, width: w / px, height: h / px)
    }

    private func remotePoint(_ e: NSEvent) -> (UInt16, UInt16) {
        remotePoint(window: e.locationInWindow)
    }

    private func remotePoint(window location: NSPoint) -> (UInt16, UInt16) {
        let p = convert(location, from: nil)
        let r = videoRect
        let nx = min(max((p.x - r.minX) / r.width, 0), 1)
        let ny = min(max((r.maxY - p.y) / r.height, 0), 1)
        return (UInt16(nx * 65535), UInt16(ny * 65535))
    }

    // MARK: Cursor

    override func resetCursorRects() {
        addCursorRect(bounds, cursor: inputEnabled ? currentCursor : .arrow)
    }

    private var currentCursor: NSCursor {
        guard cursorVisible else { return SessionView.blankCursor }
        if let c = cursors[cursorID] { return c }
        guard let img = cursorImages[cursorID] else { return .arrow }
        let c = makeCursor(img)
        cursors[cursorID] = c
        return c
    }

    /// Any thread.
    func updateCursor(id: UInt64, visible: Bool, image: CursorImage?) {
        DispatchQueue.main.async { [self] in
            if let image {
                cursorImages[image.id] = image
                cursors[image.id] = nil
                if cursorImages.count > 64 { cursorImages = [image.id: image]; cursors.removeAll() }
            }
            cursorID = id
            cursorVisible = visible
            window?.invalidateCursorRects(for: self)
            if inputEnabled, let w = window, w.isKeyWindow, isMouseInside() {
                currentCursor.set()
            }
        }
    }

    private func isMouseInside() -> Bool {
        guard let w = window else { return false }
        let p = convert(w.mouseLocationOutsideOfEventStream, from: nil)
        return bounds.contains(p)
    }

    private func makeCursor(_ c: CursorImage) -> NSCursor {
        guard let provider = CGDataProvider(data: c.rgba as CFData),
              let cg = CGImage(width: c.width, height: c.height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: c.width * 4,
                               space: CGColorSpace(name: CGColorSpace.sRGB)!,
                               bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
                               provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
        else { return .arrow }
        // Show the cursor at the same size as the remote screen is drawn.
        let pointsPerPixel = videoRect.width / max(videoSize.width, 1)
        let size = NSSize(width: CGFloat(c.width) * pointsPerPixel, height: CGFloat(c.height) * pointsPerPixel)
        let img = NSImage(cgImage: cg, size: size)
        let hot = NSPoint(x: CGFloat(c.hotX) * pointsPerPixel, y: CGFloat(c.hotY) * pointsPerPixel)
        return NSCursor(image: img, hotSpot: hot)
    }

    // MARK: Mouse

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseMoved, .activeInKeyWindow, .inVisibleRect, .cursorUpdate], owner: self))
    }

    override func cursorUpdate(with event: NSEvent) {
        (inputEnabled ? currentCursor : NSCursor.arrow).set()
    }

    private func move(_ e: NSEvent) {
        guard inputEnabled, let session else { return }
        let (x, y) = remotePoint(e)
        session.mouseMove(x: x, y: y, display: display)
    }

    /// Left and right swapped on the PC (the PC's Edit sheet).
    var swapButtons = false

    private func button(_ b: UInt8, _ down: Bool, _ e: NSEvent) {
        guard inputEnabled, let session else { return }
        if down { send(keyboard.mouseDown(e.modifierFlags)) }
        let (x, y) = remotePoint(e)
        session.mouseButton(swapButtons && b < 2 ? 1 - b : b, down: down, x: x, y: y, display: display)
    }

    override func mouseMoved(with e: NSEvent) { move(e) }
    override func mouseDragged(with e: NSEvent) { move(e) }
    override func rightMouseDragged(with e: NSEvent) { move(e) }
    override func otherMouseDragged(with e: NSEvent) { move(e) }

    override func mouseDown(with e: NSEvent) {
        if window?.firstResponder !== self { window?.makeFirstResponder(self) }
        button(0, true, e)
    }
    override func mouseUp(with e: NSEvent) { button(0, false, e) }
    override func rightMouseDown(with e: NSEvent) { button(1, true, e) }
    override func rightMouseUp(with e: NSEvent) { button(1, false, e) }
    override func otherMouseDown(with e: NSEvent) { if let b = otherButton(e) { button(b, true, e) } }
    override func otherMouseUp(with e: NSEvent) { if let b = otherButton(e) { button(b, false, e) } }

    private func otherButton(_ e: NSEvent) -> UInt8? {
        switch e.buttonNumber {
        case 2: 2
        case 3: 3
        case 4: 4
        default: nil
        }
    }

    override func scrollWheel(with e: NSEvent) {
        guard inputEnabled, let session else { return }
        keyboard.cmdTaken()
        if e.phase == .began || e.phase == .mayBegin { scrollX = 0; scrollY = 0 }
        if e.hasPreciseScrollingDeltas {
            // Trackpad: about 40 points of travel per wheel notch.
            scrollY += e.scrollingDeltaY * 3
            scrollX += e.scrollingDeltaX * 3
        } else {
            scrollY += e.scrollingDeltaY * 120
            scrollX += e.scrollingDeltaX * 120
        }
        let dy = Int16(clamping: Int(scrollY))
        let dx = Int16(clamping: Int(scrollX))
        guard dx != 0 || dy != 0 else { return }
        scrollY -= Double(dy)
        scrollX -= Double(dx)
        session.wheel(dx: -dx, dy: dy)
    }

    // MARK: Files dropped from Finder

    /// Takes files dropped on the PC's screen; nil while the PC can't.
    var onDropFiles: (([URL]) -> Void)? {
        didSet {
            if onDropFiles != nil { registerForDraggedTypes([.fileURL]) } else { unregisterDraggedTypes() }
        }
    }

    private func droppedFiles(_ info: NSDraggingInfo) -> [URL]? {
        let urls = info.draggingPasteboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]
        return urls?.isEmpty == false ? urls : nil
    }

    /// The PC's pointer follows the drag, so the folder under it shows where the files go.
    private func dragOver(_ info: NSDraggingInfo) -> NSDragOperation {
        guard inputEnabled, onDropFiles != nil, droppedFiles(info) != nil, let session else { return [] }
        let (x, y) = remotePoint(window: info.draggingLocation)
        session.mouseMove(x: x, y: y)
        return .copy
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation { dragOver(sender) }
    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation { dragOver(sender) }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        guard dragOver(sender) == .copy, let urls = droppedFiles(sender) else { return false }
        onDropFiles?(urls)
        window?.makeKeyAndOrderFront(nil)
        return true
    }

    // MARK: Trackpad gestures

    private var pinch: CGFloat = 0

    /// Pinch: Ctrl + wheel, which zooms in Windows apps (and on Linux; a Mac
    /// has no such shortcut).
    override func magnify(with e: NSEvent) {
        guard inputEnabled, Prefs.pinchToZoom, keyboard.platform != .mac, let session else { return }
        if e.phase == .began { pinch = 0 }
        pinch += e.magnification
        // About one wheel notch per 8 % of pinch.
        let notches = Int(pinch / 0.08)
        guard notches != 0 else { return }
        pinch -= CGFloat(notches) * 0.08
        session.key(0x1D, down: true)
        session.wheel(dx: 0, dy: Int16(clamping: notches * 120))
        session.key(0x1D, down: false)
    }

    /// Three-finger swipes (when Trackpad settings hand them to apps): up or
    /// down opens and closes Task View, left and right switch virtual desktops.
    override func swipe(with e: NSEvent) {
        guard inputEnabled, Prefs.swipeGestures, let session else { return }
        let keys: [UInt16]
        if let other = Self.swipeKeys(e, keyboard.platform) {
            keys = other
        } else if e.deltaX > 0 {
            keys = [0x1D, 0x15B, 0x14B]
        } else if e.deltaX < 0 {
            keys = [0x1D, 0x15B, 0x14D]
        } else if e.deltaY != 0 {
            keys = [0x15B, 0x0F]
        } else {
            return
        }
        for k in keys { session.key(k, down: true) }
        for k in keys.reversed() { session.key(k, down: false) }
    }

    /// The same swipes on a Mac (Mission Control, ⌃← and ⌃→ between Spaces)
    /// and in GNOME (the overview, Ctrl+Alt+← and → between workspaces); nil
    /// for Windows.
    private static func swipeKeys(_ e: NSEvent, _ platform: HostPlatform) -> [UInt16]? {
        let modifiers: [UInt16]
        switch platform {
        case .mac: modifiers = [0x1D]
        case .linux: modifiers = [0x1D, 0x38]
        case .windows, .other: return nil
        }
        if e.deltaX > 0 { return modifiers + [0x14B] }
        if e.deltaX < 0 { return modifiers + [0x14D] }
        guard e.deltaY != 0 else { return [] }
        return platform == .mac ? [0x1D, 0x148] : [0x15B]
    }

    // MARK: Keyboard

    /// Key events are taken before AppKit's menu shortcuts so ⌘C, ⌘W… reach
    /// the PC; a few app shortcuts stay with the Mac.
    private func installMonitor() {
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        guard window != nil else { return }
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp, .flagsChanged]) { [weak self] e in
            guard let self, self.capturesKeys(e) else { return e }
            return self.handleKey(e) ? nil : e
        }
    }

    /// In full screen, ⌘ arrow keys are taken before other apps' shortcuts
    /// (see ShortcutTap), only while this window is in front.
    private func observeWindow() {
        windowObservers.forEach(NotificationCenter.default.removeObserver)
        windowObservers = []
        updateShortcutTap()
        guard let window else { return }
        let watch: [(Notification.Name, AnyObject?)] = [
            (NSWindow.didEnterFullScreenNotification, window), (NSWindow.didExitFullScreenNotification, window),
            (NSWindow.didBecomeKeyNotification, window), (NSWindow.didResignKeyNotification, window),
            (NSApplication.didBecomeActiveNotification, nil), (NSApplication.didResignActiveNotification, nil),
        ]
        windowObservers = watch.map { name, object in
            NotificationCenter.default.addObserver(forName: name, object: object, queue: .main) { [weak self] _ in
                self?.updateShortcutTap()
            }
        }
    }

    private func updateShortcutTap() {
        guard inputEnabled, NSApp.isActive, let w = window, w.isKeyWindow, w.styleMask.contains(.fullScreen) else {
            shortcutTap.stop()
            return
        }
        if !TestMode.active { ShortcutTap.askOnce() }
        shortcutTap.start()
    }

    private func capturesKeys(_ e: NSEvent) -> Bool {
        guard inputEnabled, let w = window, e.window === w, w.isKeyWindow, w.attachedSheet == nil, w.firstResponder === self else { return false }
        return true
    }

    private func isReserved(_ e: NSEvent) -> Bool {
        let f = e.modifierFlags.intersection(.deviceIndependentFlagsMask)
        guard f.contains(.command) else { return false }
        let key = e.charactersIgnoringModifiers?.lowercased() ?? ""
        let code = Int(e.keyCode)
        if f.contains(.control) && code == kVK_ANSI_F { return true } // full screen
        if f.contains(.control) || f.contains(.shift) { return false }
        switch key {
        case "q", "h", ",", "`": return true
        default: return false
        }
    }

    private func handleKey(_ e: NSEvent) -> Bool {
        switch e.type {
        case .flagsChanged:
            let caps = e.modifierFlags.contains(.capsLock)
            if caps != lastCaps {
                lastCaps = caps
                session?.lockKeys(caps: caps, num: true)
            }
            send(keyboard.flagsChanged(e))
            return true
        case .keyDown:
            if isReserved(e) {
                keyboard.cmdTaken()
                return false
            }
            if isPasteShortcut(e), let onBeforePaste {
                let deferred = onBeforePaste { [weak self] in
                    guard let self, self.inputEnabled, let session = self.session else { return }
                    // Ctrl+V; ⌘V on a Mac, where ⌘ goes as the Windows key.
                    let modifier: UInt16 = self.keyboard.platform == .mac ? 0x15B : 0x1D
                    let held = self.keyboard.down.contains(modifier)
                    if !held { session.key(modifier, down: true) }
                    session.key(0x2F, down: true)
                    session.key(0x2F, down: false)
                    if !held { session.key(modifier, down: false) }
                }
                if deferred {
                    send(keyboard.syncModifiers(e.modifierFlags))
                    keyboard.cmdTaken()
                    swallowPasteUp = true
                    return true
                }
            }
            send(keyboard.keyDown(e))
            return true
        case .keyUp:
            if isReserved(e) { return false }
            if swallowPasteUp && Int(e.keyCode) == kVK_ANSI_V {
                swallowPasteUp = false
                return true
            }
            send(keyboard.keyUp(e))
            return true
        default:
            return false
        }
    }

    private func isPasteShortcut(_ e: NSEvent) -> Bool {
        guard Int(e.keyCode) == kVK_ANSI_V, !e.isARepeat else { return false }
        let f = e.modifierFlags.intersection(.deviceIndependentFlagsMask)
        if keyboard.mode == .mac || keyboard.platform == .mac {
            return f == .command
        }
        return f == .control
    }

    private func send(_ outputs: [KeyboardMapper.Output]) {
        guard let session else { return }
        for o in outputs {
            switch o {
            case let .key(sc, down): session.key(sc, down: down)
            case let .text(t): session.text(t)
            case .sas: onSAS?()
            }
        }
    }

    /// Test runs: feeds a synthetic key event through the normal keyboard path
    /// (the window can't take focus while the Mac is locked).
    func testKey(_ e: NSEvent) {
        _ = handleKey(e)
    }

    func releaseKeys() {
        send(keyboard.releaseAll())
        session?.releaseAll()
    }

    func syncLockKeys() {
        let caps = NSEvent.modifierFlags.contains(.capsLock)
        lastCaps = caps
        session?.lockKeys(caps: caps, num: true)
    }

    // Swallow keys AppKit would otherwise beep on.
    override func keyDown(with event: NSEvent) {}
    override func keyUp(with event: NSEvent) {}
}
