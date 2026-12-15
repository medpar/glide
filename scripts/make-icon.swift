// Renders the Glide app icon (full-bleed; macOS applies the rounded mask).
import AppKit

let out = CommandLine.arguments[1]
let sizes: [(Int, String)] = [(16, "16"), (32, "16@2x"), (32, "32"), (64, "32@2x"), (128, "128"), (256, "128@2x"),
                              (256, "256"), (512, "256@2x"), (512, "512"), (1024, "512@2x")]

func render(_ px: Int) -> Data {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8, samplesPerPixel: 4,
                               hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let ctx = NSGraphicsContext.current!.cgContext
    let s = CGFloat(px)
    let space = CGColorSpace(name: CGColorSpace.sRGB)!
    // Background: deep blue, lighter towards the top.
    let bg = CGGradient(colorsSpace: space, colors: [
        CGColor(srgbRed: 0.07, green: 0.30, blue: 0.80, alpha: 1),
        CGColor(srgbRed: 0.20, green: 0.55, blue: 1.00, alpha: 1),
    ] as CFArray, locations: [0, 1])!
    ctx.drawLinearGradient(bg, start: CGPoint(x: 0, y: 0), end: CGPoint(x: 0, y: s), options: [])
    // Soft light from the top left.
    let glow = CGGradient(colorsSpace: space, colors: [
        CGColor(srgbRed: 1, green: 1, blue: 1, alpha: 0.22), CGColor(srgbRed: 1, green: 1, blue: 1, alpha: 0),
    ] as CFArray, locations: [0, 1])!
    ctx.drawRadialGradient(glow, startCenter: CGPoint(x: s * 0.25, y: s * 0.85), startRadius: 0,
                           endCenter: CGPoint(x: s * 0.25, y: s * 0.85), endRadius: s * 0.75, options: [])
    // The mark: a forward chevron with a fainter trailing one, as if gliding.
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    func chevron(_ x: CGFloat, _ alpha: CGFloat, _ width: CGFloat) {
        ctx.setStrokeColor(CGColor(srgbRed: 1, green: 1, blue: 1, alpha: alpha))
        ctx.setLineWidth(s * width)
        ctx.beginPath()
        ctx.move(to: CGPoint(x: s * x, y: s * 0.71))
        ctx.addLine(to: CGPoint(x: s * (x + 0.20), y: s * 0.50))
        ctx.addLine(to: CGPoint(x: s * x, y: s * 0.29))
        ctx.strokePath()
    }
    chevron(0.27, 0.38, 0.085)
    chevron(0.45, 1.0, 0.105)
    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])!
}

var images: [String] = []
for (px, name) in sizes {
    let file = "icon_\(name).png"
    try! render(px).write(to: URL(fileURLWithPath: out).appendingPathComponent(file))
    let base = name.replacingOccurrences(of: "@2x", with: "")
    let scale = name.hasSuffix("@2x") ? "2x" : "1x"
    images.append("{\"filename\":\"\(file)\",\"idiom\":\"mac\",\"scale\":\"\(scale)\",\"size\":\"\(base)x\(base)\"}")
}
let json = "{\"images\":[\(images.joined(separator: ","))],\"info\":{\"author\":\"xcode\",\"version\":1}}"
try! json.write(to: URL(fileURLWithPath: out).appendingPathComponent("Contents.json"), atomically: true, encoding: .utf8)
