import AppKit

/// "Use all monitors": one more of the PC's screens, full screen in its own
/// Space on another of this Mac's screens.
final class ExtraDisplayWindow: NSWindowController, NSWindowDelegate {
    /// The PC's display number: 1, 2…
    let index: UInt32
    /// The Mac screen it covers.
    private(set) var screenID: CGDirectDisplayID
    let decoder = VideoDecoder()
    let view: SessionView
    private let renderer: Renderer
    private var frameSize = CGSize.zero
    var onClose: ((ExtraDisplayWindow) -> Void)?
    private var closing = false

    init?(index: UInt32, screen: NSScreen, title: String, session: RemoteSession?) {
        guard let renderer = Renderer() else { return nil }
        self.index = index
        self.renderer = renderer
        screenID = screen.displayID
        view = SessionView(renderer: renderer)
        view.display = index
        view.session = session
        view.keyboard.mode = Prefs.keyboardMode

        let win = NSWindow(contentRect: screen.visibleFrame, styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false, screen: screen)
        win.title = title
        win.collectionBehavior = [.fullScreenPrimary, .managed]
        win.backgroundColor = .black
        win.tabbingMode = .disallowed
        win.isReleasedWhenClosed = false
        win.animationBehavior = .documentWindow
        view.frame = NSRect(origin: .zero, size: screen.visibleFrame.size)
        view.autoresizingMask = [.width, .height]
        win.contentView = view
        super.init(window: win)
        win.delegate = self

        decoder.onFrame = { [weak self] frame in
            guard let self else { return }
            self.renderer.submit(frame)
            let size = CGSize(width: CVPixelBufferGetWidth(frame.pixelBuffer), height: CVPixelBufferGetHeight(frame.pixelBuffer))
            if size != self.frameSize {
                self.frameSize = size
                DispatchQueue.main.async {
                    self.view.videoSize = size
                    self.view.inputEnabled = true
                }
            }
        }
        decoder.onNeedKeyframe = { [weak view] in
            view?.session?.command(["display_keyframe": index])
        }
    }

    required init?(coder: NSCoder) { fatalError() }

    /// Shows the window full screen on its Mac screen.
    func present() {
        guard let win = window else { return }
        win.setFrame(win.screen?.visibleFrame ?? win.frame, display: false)
        showWindow(nil)
        if !win.styleMask.contains(.fullScreen) { win.toggleFullScreen(nil) }
    }

    func move(to screen: NSScreen) {
        screenID = screen.displayID
        guard let win = window, win.screen?.displayID != screen.displayID else { return }
        if win.styleMask.contains(.fullScreen) {
            // Leave full screen, move, then go full screen on the new screen.
            win.toggleFullScreen(nil)
            DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in
                guard let self, let win = self.window else { return }
                win.setFrame(screen.visibleFrame, display: true)
                if !win.styleMask.contains(.fullScreen) { win.toggleFullScreen(nil) }
            }
        } else {
            win.setFrame(screen.visibleFrame, display: true)
        }
    }

    func updateCursor(id: UInt64, visible: Bool, image: CursorImage?) {
        view.updateCursor(id: id, visible: visible, image: image)
    }

    /// Closes it without telling the session (the session is ending).
    func shutdown() {
        onClose = nil
        close()
    }

    func windowDidBecomeKey(_ notification: Notification) {
        if view.inputEnabled { window?.makeFirstResponder(view) }
    }

    func windowDidResignKey(_ notification: Notification) {
        view.releaseKeys()
    }

    func windowDidChangeOcclusionState(_ notification: Notification) {
        let visible = window?.occlusionState.contains(.visible) ?? true
        renderer.setOccluded(!visible && !TestMode.active)
    }

    func windowWillClose(_ notification: Notification) {
        guard !closing else { return }
        closing = true
        decoder.shutdown()
        renderer.stop()
        onClose?(self)
    }
}

extension NSScreen {
    var displayID: CGDirectDisplayID {
        (deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value ?? 0
    }
}
