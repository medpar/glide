// Glide Connect's icon: Glide's mark as scripts/make-icon.swift renders it,
// with the rounded corners Windows doesn't add itself (as the PC's tray
// icon has), packed as Assets/Glide.ico.
//
//   swift windows/make-icon.swift
import AppKit

let root = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent().deletingLastPathComponent()
let work = FileManager.default.temporaryDirectory.appendingPathComponent("glide-connect-icon")
try? FileManager.default.removeItem(at: work)
try! FileManager.default.createDirectory(at: work, withIntermediateDirectories: true)
let render = Process()
render.executableURL = URL(fileURLWithPath: "/usr/bin/swift")
render.arguments = [root.appendingPathComponent("scripts/make-icon.swift").path, work.path]
try! render.run()
render.waitUntilExit()
let art = NSImage(contentsOf: work.appendingPathComponent("icon_512@2x.png"))!

func png(_ px: Int) -> Data {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8, samplesPerPixel: 4,
                               hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    NSGraphicsContext.current!.imageInterpolation = .high
    let s = CGFloat(px)
    let inset = s * 0.04
    let box = NSRect(x: inset, y: inset, width: s - 2 * inset, height: s - 2 * inset)
    NSBezierPath(roundedRect: box, xRadius: s * 0.22, yRadius: s * 0.22).addClip()
    art.draw(in: box)
    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])!
}

// The sizes Windows asks an icon for, from 100% to 400% scale.
let sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
let images = sizes.map(png)
var ico = Data()
func le16(_ v: Int) { ico.append(contentsOf: [UInt8(v & 0xFF), UInt8(v >> 8 & 0xFF)]) }
func le32(_ v: Int) { le16(v & 0xFFFF); le16(v >> 16) }
le16(0); le16(1); le16(sizes.count)
var offset = 6 + 16 * sizes.count
for (px, data) in zip(sizes, images) {
    ico.append(UInt8(px == 256 ? 0 : px)); ico.append(UInt8(px == 256 ? 0 : px))
    ico.append(0); ico.append(0)
    le16(1); le16(32)
    le32(data.count); le32(offset)
    offset += data.count
}
images.forEach { ico.append($0) }
try! ico.write(to: root.appendingPathComponent("windows/GlideConnect/Assets/Glide.ico"))
try! png(256).write(to: root.appendingPathComponent("windows/GlideConnect/Assets/Glide.png"))
