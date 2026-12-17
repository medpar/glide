import CoreGraphics
import Foundation

/// What fingers on the PC's picture do, in both input modes. Turns touch
/// positions (view points) and times into pointer moves, clicks, scrolling
/// and zooming, the same way for real touches and for tests that replay them.
///
/// Trackpad: one finger moves the pointer; tap to click, tap with two
/// fingers to right-click, tap then touch again and drag to drag.
/// Touch: the pointer goes where the finger is; tap to click, touch and hold
/// to right-click, drag to drag. Both: two fingers scroll, or pinch to zoom.
final class TouchInput {
    enum Action: Equatable {
        /// The pointer moves by this much finger travel, accelerated (trackpad).
        case moveBy(CGFloat, CGFloat)
        /// The pointer goes to this point of the view (touch).
        case moveTo(CGPoint)
        /// A button goes down or up where the pointer is (0 left, 1 right).
        case button(UInt8, down: Bool)
        /// A button pressed and released where the pointer is.
        case click(UInt8)
        /// The fingers scrolled by this much (points; positive is right and down).
        case scroll(CGFloat, CGFloat)
        /// Two fingers lifted while scrolling this fast (points a second): it keeps going.
        case fling(CGFloat, CGFloat)
        case zoom(CGFloat, around: CGPoint)
        case pan(CGFloat, CGFloat)
        case haptic(Haptic)
    }

    enum Haptic: Equatable { case click, rightClick, drag }

    var mode: InputMode = .trackpad {
        didSet { if mode != oldValue { cancel() } }
    }
    var emit: (Action) -> Void = { _ in }
    /// Runs `work` after a delay unless the returned closure cancels it.
    var after: (TimeInterval, @escaping () -> Void) -> () -> Void = { delay, work in
        let item = DispatchWorkItem(block: work)
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
        return item.cancel
    }

    // Tuning, in points and seconds.
    static let tapTime: TimeInterval = 0.3
    static let tapTravel: CGFloat = 10
    /// Finger travel before the pointer starts moving, so a tap clicks where the pointer was.
    static let moveSlop: CGFloat = 3
    /// A touch this soon after a tap, this close, drags (trackpad) or double-clicks in the same place (touch).
    static let followTime: TimeInterval = 0.35
    static let followDistance: CGFloat = 45
    static let holdTime: TimeInterval = 0.5
    static let dragSlop: CGFloat = 8

    private struct One {
        let id: Int
        let start: CGPoint
        let t0: TimeInterval
        var last: CGPoint
        var lastT: TimeInterval
        var travel: CGFloat = 0
        /// Trackpad: the pointer has started to follow the finger.
        var moving = false
        /// Trackpad: this touch began right after a tap, so moving it drags.
        var afterTap = false
        var dragging = false
        /// Touch: the hold already right-clicked.
        var held = false
        /// Touch: where the pointer went for this touch.
        var target: CGPoint
    }

    private struct Two {
        enum Kind { case undecided, scroll, pinch }
        let t0: TimeInterval
        let startCentroid: CGPoint
        let startSpan: CGFloat
        var centroid: CGPoint
        var span: CGFloat
        var kind = Kind.undecided
        /// Recent centroids, for the speed when the fingers lift.
        var samples: [(t: TimeInterval, p: CGPoint)] = []
    }

    private enum State {
        case idle
        case one(One)
        case two(Two)
        /// Waiting for every finger to lift before anything new starts.
        case finished
    }

    private var state = State.idle
    private var touches: [Int: CGPoint] = [:]
    private var lastTap: (t: TimeInterval, p: CGPoint)?
    private var cancelHold: (() -> Void)?

    // MARK: Touches

    func began(_ new: [(id: Int, p: CGPoint)], time t: TimeInterval) {
        for (id, p) in new { touches[id] = p }
        switch state {
        case .idle where touches.count == 1:
            let (id, p) = new[0]
            beginOne(id: id, at: p, time: t)
        case .idle, .one:
            if case let .one(o) = state { endOneForTwo(o) }
            if touches.count == 2 {
                let (c, s) = centroidAndSpan()
                state = .two(Two(t0: t, startCentroid: c, startSpan: s, centroid: c, span: s, samples: [(t, c)]))
            } else {
                state = .finished
            }
        case .two:
            // A third finger: whatever two were doing stops there.
            state = .finished
        case .finished:
            break
        }
    }

    func moved(_ changed: [(id: Int, p: CGPoint)], time t: TimeInterval) {
        for (id, p) in changed where touches[id] != nil { touches[id] = p }
        switch state {
        case var .one(o):
            guard let p = touches[o.id] else { return }
            moveOne(&o, to: p, time: t)
            state = .one(o)
        case var .two(g):
            guard touches.count == 2 else { return }
            moveTwo(&g, time: t)
            state = .two(g)
        case .idle, .finished:
            break
        }
    }

    func ended(_ gone: [(id: Int, p: CGPoint)], time t: TimeInterval) {
        for (id, p) in gone where touches[id] != nil { touches[id] = p }
        switch state {
        case let .one(o):
            if let p = touches[o.id], gone.contains(where: { $0.id == o.id }) { endOne(o, at: p, time: t) }
        case let .two(g):
            endTwo(g, time: t)
            state = .finished
        case .idle, .finished:
            break
        }
        for (id, _) in gone { touches[id] = nil }
        if touches.isEmpty { state = .idle }
    }

    /// The system took the touches (a phone call, a gesture of its own).
    func cancel() {
        cancelHold?()
        cancelHold = nil
        if case let .one(o) = state, o.dragging { emit(.button(0, down: false)) }
        touches.removeAll()
        state = .idle
    }

    // MARK: One finger

    private func beginOne(id: Int, at p: CGPoint, time t: TimeInterval) {
        var o = One(id: id, start: p, t0: t, last: p, lastT: t, target: p)
        let follows = lastTap.map { t - $0.t < TouchInput.followTime && distance($0.p, p) < TouchInput.followDistance } ?? false
        switch mode {
        case .trackpad:
            o.afterTap = follows
        case .touch:
            // A second tap lands exactly on the first, so the PC sees a double-click.
            if follows, let tap = lastTap { o.target = tap.p }
            emit(.moveTo(o.target))
            cancelHold = after(TouchInput.holdTime) { [weak self] in self?.hold(id) }
        }
        state = .one(o)
    }

    private func moveOne(_ o: inout One, to p: CGPoint, time t: TimeInterval) {
        let d = CGPoint(x: p.x - o.last.x, y: p.y - o.last.y)
        let dt = max(t - o.lastT, 0.001)
        o.travel += hypot(d.x, d.y)
        o.last = p
        o.lastT = t
        switch mode {
        case .trackpad:
            if o.moving {
                let gain = TouchInput.acceleration(speed: hypot(d.x, d.y) / dt)
                emit(.moveBy(d.x * gain, d.y * gain))
            } else {
                guard o.travel >= TouchInput.moveSlop else { return }
                o.moving = true
                // The pointer catches up with the finger.
                emit(.moveBy(p.x - o.start.x, p.y - o.start.y))
            }
            if o.afterTap && !o.dragging {
                // Down only once the pointer has left the spot of the tap, so
                // the PC doesn't take the two presses for a double-click.
                o.dragging = true
                emit(.button(0, down: true))
                emit(.haptic(.drag))
            }
        case .touch:
            if !o.dragging && !o.held && distance(p, o.start) > TouchInput.dragSlop {
                cancelHold?()
                cancelHold = nil
                o.dragging = true
                emit(.button(0, down: true))
            }
            if o.dragging { emit(.moveTo(p)) }
        }
    }

    private func endOne(_ o: One, at p: CGPoint, time t: TimeInterval) {
        cancelHold?()
        cancelHold = nil
        if o.dragging {
            if mode == .touch { emit(.moveTo(p)) }
            emit(.button(0, down: false))
            lastTap = nil
            return
        }
        switch mode {
        case .trackpad:
            guard t - o.t0 < TouchInput.tapTime && o.travel < TouchInput.tapTravel else { return }
            emit(.click(0))
            emit(.haptic(.click))
            lastTap = (t, p)
        case .touch:
            guard !o.held else { return }
            emit(.click(0))
            emit(.haptic(.click))
            lastTap = (t, o.target)
        }
    }

    /// A second finger came down: a one-finger drag ends there.
    private func endOneForTwo(_ o: One) {
        cancelHold?()
        cancelHold = nil
        if o.dragging { emit(.button(0, down: false)) }
    }

    private func hold(_ id: Int) {
        cancelHold = nil
        guard case var .one(o) = state, o.id == id, !o.dragging, !o.held else { return }
        o.held = true
        state = .one(o)
        emit(.click(1))
        emit(.haptic(.rightClick))
    }

    // MARK: Two fingers

    private func moveTwo(_ g: inout Two, time t: TimeInterval) {
        let (c, s) = centroidAndSpan()
        // Once decided, the gesture counts from where the fingers came down.
        var from = (centroid: g.centroid, span: g.span)
        if g.kind == .undecided {
            // Fingers that come down close together pinch with less travel.
            if abs(s - g.startSpan) > min(24, g.startSpan / 4) {
                g.kind = .pinch
            } else if distance(c, g.startCentroid) > 8 {
                g.kind = .scroll
                // The PC scrolls what's under the pointer: in Touch mode, what's under the fingers.
                if mode == .touch { emit(.moveTo(g.startCentroid)) }
            }
            from = (g.startCentroid, g.startSpan)
        }
        let dc = CGPoint(x: c.x - from.centroid.x, y: c.y - from.centroid.y)
        let ratio = from.span > 0 ? s / from.span : 1
        switch g.kind {
        case .pinch:
            emit(.zoom(ratio, around: c))
            emit(.pan(dc.x, dc.y))
        case .scroll:
            emit(.scroll(dc.x, dc.y))
            g.samples.append((t, c))
            g.samples.removeAll { t - $0.t > 0.1 }
        case .undecided:
            break
        }
        g.centroid = c
        g.span = s
    }

    private func endTwo(_ g: Two, time t: TimeInterval) {
        switch g.kind {
        case .undecided:
            guard t - g.t0 < TouchInput.tapTime else { return }
            if mode == .touch { emit(.moveTo(g.startCentroid)) }
            emit(.click(1))
            emit(.haptic(.rightClick))
        case .scroll:
            guard let first = g.samples.first, let last = g.samples.last, last.t - first.t > 0.01, t - last.t < 0.05 else { return }
            let dt = CGFloat(last.t - first.t)
            emit(.fling((last.p.x - first.p.x) / dt, (last.p.y - first.p.y) / dt))
        case .pinch:
            break
        }
    }

    // MARK: Helpers

    private func centroidAndSpan() -> (CGPoint, CGFloat) {
        let ps = Array(touches.values.prefix(2))
        guard ps.count == 2 else { return (ps.first ?? .zero, 0) }
        return (CGPoint(x: (ps[0].x + ps[1].x) / 2, y: (ps[0].y + ps[1].y) / 2), distance(ps[0], ps[1]))
    }

    private func distance(_ a: CGPoint, _ b: CGPoint) -> CGFloat { hypot(a.x - b.x, a.y - b.y) }

    /// Pointer speed for finger speed (points a second): exact when slow,
    /// up to 2.5× when flicked, so one swipe crosses the screen.
    static func acceleration(speed: CGFloat) -> CGFloat {
        let x = min(max((speed - 80) / (900 - 80), 0), 1)
        return 1 + 1.5 * x * x * (3 - 2 * x)
    }
}
