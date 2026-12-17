import UIKit

/// The PC's screen, edge to edge: the Metal layer with the picture and, above
/// it, the PC's mouse pointer. Touches and keys go up to the session's
/// view controller.
final class SessionView: UIView {
    let renderer: Renderer
    private let cursorLayer = CALayer()
    private var cursorImages: [UInt64: CGImage] = [:]
    private var cursorShapes: [UInt64: CursorImage] = [:]
    private var cursorID: UInt64 = 0
    private var cursorVisible = true
    /// Shows the PC's pointer where `pointer` is (trackpad mode).
    var showsCursor = false { didSet { updateCursor() } }

    var viewport = Viewport() {
        didSet { if viewport != oldValue { placePicture() } }
    }
    /// Where the PC's pointer is, 0…1 each way.
    var pointer = CGPoint(x: 0.5, y: 0.5) {
        didSet { updateCursor() }
    }
    var onLayout: () -> Void = {}

    init(renderer: Renderer) {
        self.renderer = renderer
        super.init(frame: .zero)
        backgroundColor = .black
        isMultipleTouchEnabled = true
        layer.addSublayer(renderer.layer)
        cursorLayer.actions = ["position": NSNull(), "bounds": NSNull(), "contents": NSNull(), "hidden": NSNull(), "anchorPoint": NSNull()]
        cursorLayer.magnificationFilter = .linear
        cursorLayer.isHidden = true
        layer.addSublayer(cursorLayer)
    }

    required init?(coder: NSCoder) { fatalError() }

    /// Pixels per point of this screen, for a picture that lands on whole pixels.
    var nativeScale: CGFloat { window?.screen.nativeScale ?? traitCollection.displayScale }

    /// What can be seen of the PC's screen: the safe area above the keyboard.
    var visibleArea: CGRect { viewport.visible }

    override func layoutSubviews() {
        super.layoutSubviews()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        renderer.layer.frame = bounds
        renderer.layer.contentsScale = nativeScale
        CATransaction.commit()
        var v = viewport
        v.safe = safeAreaLayoutGuide.layoutFrame
        viewport = v
        placePicture()
        onLayout()
    }

    private func placePicture() {
        let s = nativeScale
        renderer.place(viewport.pixels(scale: s), drawable: CGSize(width: bounds.width * s, height: bounds.height * s))
        updateCursor()
    }

    // MARK: The PC's pointer

    /// Any thread.
    func setCursor(id: UInt64, visible: Bool, image: CursorImage?) {
        DispatchQueue.main.async { [self] in
            if let image {
                if cursorShapes.count > 64 { cursorShapes.removeAll(); cursorImages.removeAll() }
                cursorShapes[image.id] = image
                cursorImages[image.id] = nil
            }
            cursorID = id
            cursorVisible = visible
            updateCursor()
        }
    }

    private func updateCursor() {
        let frame = viewport.frame
        guard showsCursor, cursorVisible, frame.width > 0, viewport.video.width > 0 else {
            cursorLayer.isHidden = true
            return
        }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        // The pointer is drawn as large as the PC's screen is, as on the PC itself.
        let pointsPerPixel = frame.width / viewport.video.width
        if let shape = cursorShapes[cursorID], let image = cursorImage(shape) {
            cursorLayer.contents = image
            cursorLayer.bounds = CGRect(x: 0, y: 0, width: CGFloat(shape.width) * pointsPerPixel, height: CGFloat(shape.height) * pointsPerPixel)
            cursorLayer.anchorPoint = CGPoint(x: CGFloat(shape.hotX) / CGFloat(shape.width), y: CGFloat(shape.hotY) / CGFloat(shape.height))
        } else {
            cursorLayer.contents = SessionView.fallbackCursor
            cursorLayer.bounds = CGRect(x: 0, y: 0, width: 14, height: 14)
            cursorLayer.anchorPoint = CGPoint(x: 0.5, y: 0.5)
        }
        cursorLayer.position = viewport.view(pointer)
        cursorLayer.isHidden = false
        CATransaction.commit()
    }

    private func cursorImage(_ c: CursorImage) -> CGImage? {
        if let cached = cursorImages[c.id] { return cached }
        guard let provider = CGDataProvider(data: c.rgba as CFData),
              let cg = CGImage(width: c.width, height: c.height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: c.width * 4,
                               space: CGColorSpace(name: CGColorSpace.sRGB)!,
                               bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
                               provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
        else { return nil }
        cursorImages[c.id] = cg
        return cg
    }

    /// Until the PC sends its pointer's shape: a white dot.
    private static let fallbackCursor: CGImage? = {
        let r = UIGraphicsImageRenderer(size: CGSize(width: 14, height: 14))
        return r.image { ctx in
            UIColor.black.withAlphaComponent(0.6).setFill()
            ctx.cgContext.fillEllipse(in: CGRect(x: 0, y: 0, width: 14, height: 14))
            UIColor.white.setFill()
            ctx.cgContext.fillEllipse(in: CGRect(x: 2, y: 2, width: 10, height: 10))
        }.cgImage
    }()
}
