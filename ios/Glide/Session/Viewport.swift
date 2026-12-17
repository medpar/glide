import CoreGraphics

/// Where the PC's picture sits in the session view, in points: fitted to the
/// safe area at zoom 1, larger when zoomed, and moved by panning, by the
/// pointer nearing an edge and by the keyboard coming up.
struct Viewport: Equatable {
    static let maxZoom: CGFloat = 5

    /// The part of the view nothing covers: no Dynamic Island, rounded corners or home indicator.
    var safe: CGRect = .zero { didSet { clamp() } }
    /// Where the keyboard starts, from the top of the view.
    var keyboardTop: CGFloat = .infinity { didSet { clamp() } }
    /// The picture's size, in pixels.
    var video: CGSize = .zero { didSet { if video != oldValue { frame = base; clamp() } } }
    /// The picture's frame.
    private(set) var frame: CGRect = .zero

    var zoom: CGFloat { base.width > 0 ? frame.width / base.width : 1 }

    /// What can be seen of the view: the safe area above the keyboard.
    var visible: CGRect {
        var r = safe
        r.size.height = max(0, min(safe.maxY, keyboardTop) - safe.minY)
        return r
    }

    /// The picture at zoom 1: as large as fits in the safe area.
    var base: CGRect {
        guard video.width > 0, video.height > 0, safe.width > 0, safe.height > 0 else { return safe }
        let k = min(safe.width / video.width, safe.height / video.height)
        let size = CGSize(width: video.width * k, height: video.height * k)
        return CGRect(x: safe.midX - size.width / 2, y: safe.midY - size.height / 2, width: size.width, height: size.height)
    }

    /// Scales the picture by `factor` around a point of the view.
    mutating func zoom(by factor: CGFloat, around p: CGPoint) {
        let target = min(Viewport.maxZoom, max(1, zoom * factor))
        let b = base
        guard b.width > 0 else { return }
        let k = target * b.width / frame.width
        frame = CGRect(x: p.x - (p.x - frame.minX) * k, y: p.y - (p.y - frame.minY) * k,
                       width: b.width * target, height: b.height * target)
        clamp()
    }

    mutating func pan(by dx: CGFloat, _ dy: CGFloat) {
        frame.origin.x += dx
        frame.origin.y += dy
        clamp()
    }

    mutating func reset() {
        frame = base
        clamp()
    }

    /// Moves the picture so a point of the view is at least `margin` inside what can be seen.
    mutating func reveal(_ p: CGPoint, margin: CGFloat) {
        let v = visible.insetBy(dx: min(margin, visible.width / 3), dy: min(margin, visible.height / 3))
        if p.x < v.minX { frame.origin.x += v.minX - p.x } else if p.x > v.maxX { frame.origin.x -= p.x - v.maxX }
        if p.y < v.minY { frame.origin.y += v.minY - p.y } else if p.y > v.maxY { frame.origin.y -= p.y - v.maxY }
        clamp()
    }

    /// A point of the view as a position on the PC's screen, 0…1 each way.
    func desktop(_ p: CGPoint) -> CGPoint {
        guard frame.width > 0, frame.height > 0 else { return CGPoint(x: 0.5, y: 0.5) }
        return CGPoint(x: min(max((p.x - frame.minX) / frame.width, 0), 1),
                       y: min(max((p.y - frame.minY) / frame.height, 0), 1))
    }

    /// A position on the PC's screen (0…1) as a point of the view.
    func view(_ d: CGPoint) -> CGPoint {
        CGPoint(x: frame.minX + d.x * frame.width, y: frame.minY + d.y * frame.height)
    }

    /// The picture's frame in drawable pixels. At zoom 1 the PC's pixels land
    /// one to one on whole screen pixels: a fraction of a pixel off would blur every letter.
    func pixels(scale s: CGFloat) -> CGRect {
        var r = CGRect(x: (frame.minX * s).rounded(), y: (frame.minY * s).rounded(),
                       width: frame.width * s, height: frame.height * s)
        if abs(r.width - video.width) <= 2 && abs(r.height - video.height) <= 2 {
            r.origin.x = (r.midX - video.width / 2).rounded(.towardZero)
            r.origin.y = (r.midY - video.height / 2).rounded(.towardZero)
            r.size = video
        }
        return r
    }

    /// Keeps the picture covering what can be seen, or centred in it when smaller.
    private mutating func clamp() {
        let b = base
        guard b.width > 0, b.height > 0 else { frame = b; return }
        let z = min(Viewport.maxZoom, max(1, frame.width > 0 ? frame.width / b.width : 1))
        frame.size = CGSize(width: b.width * z, height: b.height * z)
        let v = visible
        func fit(_ origin: CGFloat, _ size: CGFloat, _ min: CGFloat, _ len: CGFloat, _ center: CGFloat) -> CGFloat {
            size <= len ? center - size / 2 : Swift.min(min, Swift.max(min + len - size, origin))
        }
        frame.origin.x = fit(frame.minX, frame.width, v.minX, v.width, v.midX)
        frame.origin.y = fit(frame.minY, frame.height, v.minY, v.height, v.midY)
    }
}

/// The desktop asked of the PC: its size in pixels, Windows' scale for it and the frame rate.
struct FitSpec: Equatable {
    let size: CGSize
    let scalePercent: Int
    let maxFps: Int

    /// The desktop for a view of `points` on a screen of `nativeScale` pixels per point.
    /// Native pixels, so nothing is resampled; the scale sets how big the PC's
    /// text is: on a phone a Windows pixel at 100 % is two thirds of a point
    /// (200 % on a 3× iPhone), on an iPad a whole point, as on a Mac.
    static func make(points: CGSize, nativeScale: CGFloat, phone: Bool, size mode: DesktopSize, maxFps: Int) -> FitSpec? {
        guard mode != .keep, points.width >= 1, points.height >= 1, nativeScale > 0 else { return nil }
        var w = points.width * nativeScale
        var h = points.height * nativeScale
        let pointsPerDip: CGFloat = switch (phone, mode) {
        case (true, .larger): 0.5
        case (true, _): 2.0 / 3.0
        case (false, .larger): 0.75
        case (false, _): 1
        }
        var scale = nativeScale * pointsPerDip
        // Within what hardware encoders take (3840 × 2400, either way round),
        // with Windows' scale lowered to match so the PC's text keeps its size.
        let cap = min(1, 3840 / max(w, h), 2400 / min(w, h))
        w *= cap
        h *= cap
        scale *= cap
        // Windows needs at least 640 × 480; keep the shape. Video sizes are even:
        // round up, so an odd pixel is cropped rather than left black.
        let grow = max(1, 640 / max(w, h), 480 / min(w, h))
        let even = { (v: CGFloat) in CGFloat((Int(v.rounded()) + 1) / 2 * 2) }
        // Windows offers its scale in steps of 25 %.
        let percent = max(100, Int((scale * 4).rounded()) * 25)
        return FitSpec(size: CGSize(width: even(w * grow), height: even(h * grow)), scalePercent: percent, maxFps: maxFps)
    }
}
