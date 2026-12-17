import GameController
import UIKit

/// Turns what the person does into the PC's mouse and keyboard: fingers on
/// the picture (through TouchInput), the on-screen keyboard and its bar,
/// hardware keyboards, and an iPad's mouse or trackpad.
final class SessionInput: NSObject, KeyboardTarget {
    private unowned let vc: SessionViewController
    let touch = TouchInput()
    let keys = KeyMapper()
    private let haptics = Haptics()

    private var view: SessionView { vc.sessionView }
    /// The session, while input reaches the PC.
    private var session: RemoteSession? { vc.inputEnabled ? vc.session : nil }

    // Scrolling: wheel units not sent yet, and the glide after a flick.
    private var remainder = CGPoint.zero
    private var flingLink: CADisplayLink?
    private var flingVelocity = CGPoint.zero
    private var flingLast: CFTimeInterval = 0

    // A hardware key held down repeats, as on a computer.
    private var repeatTimer: Timer?
    private var repeatUsage: UInt16?

    /// The keyboard bar's key held down, so its repeats don't press the modifiers again.
    private var barHeld: UInt16?

    /// An iPad's pointer is over the picture.
    private var hovering = false {
        didSet { if hovering != oldValue { updateCursor() } }
    }
    /// The button an iPad's pointer pressed.
    private var pointerButton: UInt8 = 0

    init(_ vc: SessionViewController) {
        self.vc = vc
        super.init()
    }

    func install() {
        touch.mode = vc.inputMode
        touch.emit = { [weak self] in self?.perform($0) }

        let hover = UIHoverGestureRecognizer(target: self, action: #selector(hovered(_:)))
        view.addGestureRecognizer(hover)
        // Scroll wheels and two fingers on a trackpad; fingers on the screen go to touch.
        let scroll = UIPanGestureRecognizer(target: self, action: #selector(scrolled(_:)))
        scroll.allowedScrollTypesMask = .all
        scroll.allowedTouchTypes = []
        view.addGestureRecognizer(scroll)
        view.addInteraction(UIPointerInteraction(delegate: self))

        let nc = NotificationCenter.default
        nc.addObserver(self, selector: #selector(keyboardChanged(_:)), name: UIResponder.keyboardWillChangeFrameNotification, object: nil)
        nc.addObserver(self, selector: #selector(keyboardChanged(_:)), name: UIResponder.keyboardWillHideNotification, object: nil)
        nc.addObserver(self, selector: #selector(mouseChanged), name: .GCMouseDidBecomeCurrent, object: nil)
        nc.addObserver(self, selector: #selector(mouseChanged), name: .GCMouseDidStopBeingCurrent, object: nil)
        nc.addObserver(self, selector: #selector(lockChanged), name: UIPointerLockState.didChangeNotification, object: nil)
        use(GCMouse.current)
        updateCursor()
    }

    func setMode(_ mode: InputMode) {
        touch.mode = mode
        updateCursor()
    }

    /// The session lost the keyboard or the screen: let go of every key and button.
    func releaseAll() {
        stopRepeat()
        stopFling()
        touch.cancel()
        barHeld = nil
        let out = keys.releaseAll()
        if let s = vc.session {
            send(out, to: s)
            s.releaseAll()
        }
    }

    // MARK: Fingers

    func touchesBegan(_ touches: Set<UITouch>, _ event: UIEvent?) {
        var fingers: [(id: Int, p: CGPoint)] = []
        for t in touches {
            if t.type == .indirectPointer {
                pointerPressed(t, event, down: true)
            } else {
                fingers.append((id(t), t.location(in: view)))
            }
        }
        guard let first = touches.first, !fingers.isEmpty else { return }
        stopFling()
        haptics.prepare()
        touch.began(fingers, time: first.timestamp)
    }

    func touchesMoved(_ touches: Set<UITouch>, _ event: UIEvent?) {
        var fingers: [(id: Int, p: CGPoint)] = []
        for t in touches {
            if t.type == .indirectPointer {
                if !pointerLocked { move(to: view.viewport.desktop(t.location(in: view))) }
            } else {
                fingers.append((id(t), t.location(in: view)))
            }
        }
        guard let first = touches.first, !fingers.isEmpty else { return }
        touch.moved(fingers, time: first.timestamp)
    }

    func touchesEnded(_ touches: Set<UITouch>, _ event: UIEvent?, cancelled: Bool) {
        var fingers: [(id: Int, p: CGPoint)] = []
        for t in touches {
            if t.type == .indirectPointer {
                pointerPressed(t, event, down: false)
            } else {
                fingers.append((id(t), t.location(in: view)))
            }
        }
        guard let first = touches.first, !fingers.isEmpty else { return }
        if cancelled {
            touch.cancel()
        } else {
            touch.ended(fingers, time: first.timestamp)
        }
    }

    private func id(_ t: UITouch) -> Int { ObjectIdentifier(t).hashValue }

    private func perform(_ a: TouchInput.Action) {
        switch a {
        case let .moveBy(dx, dy):
            movePointer(by: dx, dy)
        case let .moveTo(p):
            move(to: view.viewport.desktop(p))
        case let .button(b, down):
            button(b, down: down)
            TestHooks.record("\(down ? "down" : "up") \(b)")
        case let .click(b):
            button(b, down: true)
            button(b, down: false)
            TestHooks.record("click \(b)")
        case let .scroll(dx, dy):
            scroll(by: CGPoint(x: dx, y: dy))
        case let .fling(vx, vy):
            startFling(CGPoint(x: vx, y: vy))
        case let .zoom(k, c):
            var v = view.viewport
            v.zoom(by: k, around: c)
            view.viewport = v
            TestHooks.record(String(format: "zoom %.1f", v.zoom))
        case let .pan(dx, dy):
            var v = view.viewport
            v.pan(by: dx, dy)
            view.viewport = v
        case let .haptic(h):
            haptics.play(h)
        }
    }

    // MARK: The PC's pointer

    /// Trackpad mode and a locked mouse: the pointer moves by this many points of the view.
    private func movePointer(by dx: CGFloat, _ dy: CGFloat) {
        var v = view.viewport
        let f = v.frame
        guard f.width > 0, f.height > 0 else { return }
        var p = view.pointer
        p.x = min(max(p.x + dx / f.width, 0), 1)
        p.y = min(max(p.y + dy / f.height, 0), 1)
        move(to: p)
        // Zoomed in, or with the keyboard up, the picture follows the pointer.
        v.reveal(v.view(p), margin: 24)
        view.viewport = v
    }

    private func move(to p: CGPoint) {
        view.pointer = p
        session?.mouseMove(x: SessionInput.wire(p.x), y: SessionInput.wire(p.y))
    }

    private func button(_ b: UInt8, down: Bool) {
        guard let s = session else { return }
        let p = view.pointer
        s.mouseButton(b, down: down, x: SessionInput.wire(p.x), y: SessionInput.wire(p.y))
    }

    /// 0…1 on the PC's screen as the wire's 0…65535.
    static func wire(_ v: CGFloat) -> UInt16 { UInt16((min(max(v, 0), 1) * 65535).rounded()) }

    private func updateCursor() {
        view.showsCursor = vc.inputMode == .trackpad || hovering || pointerLocked
    }

    // MARK: Scrolling

    /// Fingers moved by `d` points: the PC's content follows them, as everywhere on
    /// iOS. Three wheel units a point is about one to one at the fitted scale.
    private func scroll(by d: CGPoint) {
        guard let s = session else { return }
        let z = max(1, view.viewport.zoom)
        remainder.x -= d.x * 3 / z
        remainder.y += d.y * 3 / z
        let dx = remainder.x.rounded(.towardZero)
        let dy = remainder.y.rounded(.towardZero)
        remainder.x -= dx
        remainder.y -= dy
        guard dx != 0 || dy != 0 else { return }
        s.wheel(dx: Int16(clamping: Int(dx)), dy: Int16(clamping: Int(dy)))
        TestHooks.record("scroll")
    }

    private func startFling(_ v: CGPoint) {
        stopFling()
        guard hypot(v.x, v.y) > 150 else { return }
        flingVelocity = v
        flingLast = CACurrentMediaTime()
        let link = CADisplayLink(target: LinkTarget { [weak self] in self?.flingStep() }, selector: #selector(LinkTarget.fire))
        link.add(to: .main, forMode: .common)
        flingLink = link
    }

    private func flingStep() {
        let now = CACurrentMediaTime()
        let dt = now - flingLast
        flingLast = now
        // UIScrollView's normal deceleration: the speed falls by 0.2 % a millisecond.
        let decay = pow(0.998, dt * 1000)
        flingVelocity.x *= decay
        flingVelocity.y *= decay
        scroll(by: CGPoint(x: flingVelocity.x * dt, y: flingVelocity.y * dt))
        if hypot(flingVelocity.x, flingVelocity.y) < 20 || session == nil { stopFling() }
    }

    func stopFling() {
        flingLink?.invalidate()
        flingLink = nil
    }

    // MARK: An iPad's mouse or trackpad

    /// Locked to the session (full screen on an iPad), the pointer moves by the
    /// mouse's own movements, and nothing of iPadOS's sits at the screen's edges.
    var pointerLocked: Bool { vc.view.window?.windowScene?.pointerLockState?.isLocked == true }

    /// A click of the iPad's pointer while it moves freely over the picture.
    private func pointerPressed(_ t: UITouch, _ event: UIEvent?, down: Bool) {
        guard !pointerLocked else { return }
        if down { pointerButton = event?.buttonMask.contains(.secondary) == true ? 1 : 0 }
        move(to: view.viewport.desktop(t.location(in: view)))
        button(pointerButton, down: down)
    }

    @objc private func hovered(_ g: UIHoverGestureRecognizer) {
        switch g.state {
        case .began, .changed:
            hovering = true
            if !pointerLocked { move(to: view.viewport.desktop(g.location(in: view))) }
        default:
            hovering = false
        }
    }

    @objc private func scrolled(_ g: UIPanGestureRecognizer) {
        let t = g.translation(in: view)
        g.setTranslation(.zero, in: view)
        scroll(by: t)
    }

    @objc private func mouseChanged() {
        use(GCMouse.current)
        vc.setNeedsUpdateOfPrefersPointerLocked()
    }

    @objc private func lockChanged() {
        updateCursor()
    }

    private func use(_ mouse: GCMouse?) {
        guard let input = mouse?.mouseInput else { return }
        // GCMouse's y axis points up.
        input.mouseMovedHandler = { [weak self] _, dx, dy in
            guard let self, self.pointerLocked else { return }
            self.movePointer(by: CGFloat(dx), CGFloat(-dy))
        }
        let buttons: [(GCControllerButtonInput?, UInt8)] = [(input.leftButton, 0), (input.rightButton, 1), (input.middleButton, 2)]
            + (input.auxiliaryButtons ?? []).prefix(2).enumerated().map { ($0.element, UInt8(3 + $0.offset)) }
        for (b, index) in buttons {
            b?.pressedChangedHandler = { [weak self] _, _, pressed in
                guard let self, self.pointerLocked else { return }
                self.button(index, down: pressed)
            }
        }
    }

    // MARK: The on-screen keyboard

    @objc private func keyboardChanged(_ n: Notification) {
        var top = CGFloat.infinity
        if n.name == UIResponder.keyboardWillChangeFrameNotification,
           let end = (n.userInfo?[UIResponder.keyboardFrameEndUserInfoKey] as? NSValue)?.cgRectValue,
           let screen = view.window?.windowScene?.screen {
            let r = view.convert(end, from: screen.coordinateSpace)
            // A floating keyboard on an iPad leaves the picture where it is.
            if r.height > 0, r.maxY >= view.bounds.maxY - 1, r.minY < view.bounds.maxY { top = r.minY }
        }
        var v = view.viewport
        v.keyboardTop = top
        // What's being typed into (where the pointer is) stays above the keyboard.
        if top.isFinite { v.reveal(v.view(view.pointer), margin: 24) }
        view.viewport = v
        vc.control.place(in: v.visible)
    }

    func typed(_ text: String, modifiers: Set<Modifier>) {
        guard let s = session else { return }
        if !modifiers.isEmpty {
            for c in text {
                guard let k = Scancode.us(c) else {
                    s.text(String(c))
                    continue
                }
                var mods = modifiers
                if k.shift { mods.insert(.shift) }
                tap(k.code, with: mods, on: s)
            }
            return
        }
        // Return and Tab go as keys: apps take them as keys rather than characters.
        var run = ""
        func flush() {
            guard !run.isEmpty else { return }
            s.text(run)
            TestHooks.record("text \(run)")
            run = ""
        }
        for c in text {
            switch c {
            case "\n", "\r", "\r\n":
                flush()
                tap(Scancode.enter, with: [], on: s)
            case "\t":
                flush()
                tap(Scancode.tab, with: [], on: s)
            default:
                run.append(c)
            }
        }
        flush()
    }

    func barKey(_ code: UInt16, down: Bool, modifiers: Set<Modifier>) {
        guard let s = session else { return }
        let order = Modifier.allCases.filter(modifiers.contains)
        if down {
            if barHeld != code {
                for m in order { s.key(m.scancode, down: true) }
                barHeld = code
            }
            s.key(code, down: true)
            TestHooks.record(String(format: "key %X", code))
        } else {
            s.key(code, down: false)
            for m in order.reversed() { s.key(m.scancode, down: false) }
            barHeld = nil
        }
    }

    func sendCtrlAltDel() {
        guard let s = session else { return }
        s.command(["sas": true])
        TestHooks.record("sas")
    }

    private func tap(_ code: UInt16, with mods: Set<Modifier>, on s: RemoteSession) {
        let order = Modifier.allCases.filter(mods.contains)
        for m in order { s.key(m.scancode, down: true) }
        s.key(code, down: true)
        s.key(code, down: false)
        for m in order.reversed() { s.key(m.scancode, down: false) }
        TestHooks.record(String(format: "key %X", code))
    }

    func keyboardHidden() {
        // Keys of a hardware keyboard keep reaching the PC.
        vc.becomeFirstResponder()
    }

    // MARK: Pasting this device's clipboard

    /// Whether Paste and ⌘V send this device's clipboard to the PC.
    var canPaste: Bool { session != nil && Prefs.clipboard.sendsLocal }

    func paste(_ providers: [NSItemProvider]) {
        guard canPaste else { return }
        keys.cmdTaken()
        Clipboard.items(from: providers) { [weak self] items in
            guard let self, let s = self.session, !items.isEmpty else { return }
            s.sendClipboard(items)
            TestHooks.record("paste")
            // The PC puts it on its clipboard on another thread: give it a moment.
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [weak self] in
                guard let self, let s = self.session else { return }
                self.send(self.keys.shortcut(Scancode.v), to: s)
            }
        }
    }

    // MARK: Hardware keyboards

    func hardware(_ presses: Set<UIPress>, down: Bool) -> Bool {
        var handled = false
        for press in presses {
            guard let key = press.key else { continue }
            let usage = UInt16(truncatingIfNeeded: key.keyCode.rawValue)
            // ⌘V goes on to UIKit, which hands this device's clipboard to
            // paste(itemProviders:) without asking for permission.
            if usage == 0x19, key.modifierFlags.contains(.command), canPaste { continue }
            handled = true
            guard let s = session else { continue }
            let out = keys.press(usage, down: down, modifiers: key.modifierFlags, characters: key.characters)
            send(out, to: s)
            if down {
                startRepeat(usage, out)
            } else if usage == repeatUsage {
                stopRepeat()
            }
        }
        return handled
    }

    private func send(_ out: [KeyMapper.Output], to s: RemoteSession) {
        for o in out {
            switch o {
            case let .key(sc, down):
                s.key(sc, down: down)
                if down { TestHooks.record(String(format: "key %X", sc)) }
            case let .text(t):
                s.text(t)
                TestHooks.record("text \(t)")
            case .sas:
                s.command(["sas": true])
                TestHooks.record("sas")
            }
        }
    }

    /// iOS reports a key once however long it's held; the PC expects repeats.
    private func startRepeat(_ usage: UInt16, _ out: [KeyMapper.Output]) {
        stopRepeat()
        // Modifiers and lock keys don't repeat.
        guard !(0xE0...0xE7).contains(usage), ![0x39, 0x47, 0x53].contains(usage),
              !out.contains(.sas), let last = out.last else { return }
        // A whole sequence (⌥← is Ctrl+← pressed and released) repeats as it is;
        // otherwise the last key, as on a keyboard.
        let complete = out.contains { if case .key(_, false) = $0 { true } else { false } }
        let again = complete ? out : [last]
        repeatUsage = usage
        repeatTimer = Timer.scheduledTimer(withTimeInterval: 0.45, repeats: false) { [weak self] _ in
            self?.repeatTimer = Timer.scheduledTimer(withTimeInterval: 1.0 / 25, repeats: true) { [weak self] _ in
                guard let self, let s = self.session else {
                    self?.stopRepeat()
                    return
                }
                self.send(again, to: s)
            }
        }
    }

    private func stopRepeat() {
        repeatTimer?.invalidate()
        repeatTimer = nil
        repeatUsage = nil
    }
}

extension SessionInput: UIPointerInteractionDelegate {
    /// Over the picture, the PC's own pointer is drawn instead of the iPad's.
    func pointerInteraction(_ interaction: UIPointerInteraction, styleFor region: UIPointerRegion) -> UIPointerStyle? {
        .hidden()
    }
}

/// A display link's target that doesn't keep its owner alive.
final class LinkTarget: NSObject {
    private let action: () -> Void
    init(_ action: @escaping () -> Void) { self.action = action }
    @objc func fire() { action() }
}

/// Taps the PC feels: a light one for a click, a firmer one for a right-click.
final class Haptics {
    private let light = UIImpactFeedbackGenerator(style: .light)
    private let medium = UIImpactFeedbackGenerator(style: .medium)

    func prepare() {
        guard Prefs.haptics else { return }
        light.prepare()
        medium.prepare()
    }

    func play(_ h: TouchInput.Haptic) {
        guard Prefs.haptics else { return }
        switch h {
        case .click: light.impactOccurred()
        case .rightClick: medium.impactOccurred()
        case .drag: light.impactOccurred(intensity: 0.6)
        }
    }
}
