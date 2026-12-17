import GlideCore
import UIKit
import UniformTypeIdentifiers

/// The PC's clipboard comes to this device as soon as it changes. This
/// device's goes to the PC only when the person pastes there, with the Paste
/// button or ⌘V, so iOS never has to ask whether Glide may read it.
enum Clipboard {
    /// What the Paste button offers to paste.
    static let acceptedTypes = [UTType.utf8PlainText, .plainText, .html, .rtf, .png, .image].map(\.identifier)
    /// Under the relay's 32 MiB limit on a message.
    private static let maxBytes = 30 << 20
    /// Passwords from password managers stay on this device.
    private static let concealedTypes = ["org.nspasteboard.ConcealedType", "com.agilebits.onepassword"]

    /// Main thread.
    static func applyRemote(_ event: ClipboardEvent, mode: ClipboardMode) {
        guard mode.receivesRemote else { return }
        var item: [String: Any] = [:]
        for i in event.items {
            guard let data = decodeBase64(i.data), !data.isEmpty else { continue }
            switch i.kind {
            case "text": item[UTType.utf8PlainText.identifier] = String(decoding: data, as: UTF8.self)
            case "html": item[UTType.html.identifier] = data
            case "rtf": item[UTType.rtf.identifier] = data
            case "png": item[UTType.png.identifier] = data
            default: break
            }
        }
        guard !item.isEmpty else { return }
        UIPasteboard.general.setItems([item])
    }

    /// What the Paste button brings, read off the main thread; `done` runs on the main thread.
    static func items(from providers: [NSItemProvider], done: @escaping ([(kind: UInt32, data: Data)]) -> Void) {
        guard let p = providers.first, !p.registeredTypeIdentifiers.contains(where: concealedTypes.contains) else { return done([]) }
        let wanted: [(UTType, Int)] = [(.utf8PlainText, GLIDE_CLIP_TEXT), (.html, GLIDE_CLIP_HTML), (.rtf, GLIDE_CLIP_RTF), (.png, GLIDE_CLIP_PNG)]
        let group = DispatchGroup()
        let lock = NSLock()
        var found: [Int: Data] = [:]
        for (type, kind) in wanted where p.hasItemConformingToTypeIdentifier(type.identifier) {
            group.enter()
            p.loadDataRepresentation(forTypeIdentifier: type.identifier) { data, _ in
                if let data { lock.lock(); found[kind] = data; lock.unlock() }
                group.leave()
            }
        }
        // A picture in another format (HEIC, JPEG) goes as PNG.
        if !p.hasItemConformingToTypeIdentifier(UTType.png.identifier), p.canLoadObject(ofClass: UIImage.self) {
            group.enter()
            _ = p.loadObject(ofClass: UIImage.self) { image, _ in
                if let png = (image as? UIImage)?.pngData() { lock.lock(); found[GLIDE_CLIP_PNG] = png; lock.unlock() }
                group.leave()
            }
        }
        group.notify(queue: .main) { done(limit(found)) }
    }

    /// What ⌘V pastes, read from the pasteboard: the person asked to paste, so iOS doesn't ask.
    static func pasteboardItems() -> [(kind: UInt32, data: Data)] {
        let pb = UIPasteboard.general
        guard !pb.types.contains(where: concealedTypes.contains) else { return [] }
        var found: [Int: Data] = [:]
        if let s = pb.string { found[GLIDE_CLIP_TEXT] = Data(s.utf8) }
        if let d = pb.data(forPasteboardType: UTType.html.identifier) { found[GLIDE_CLIP_HTML] = d }
        if let d = pb.data(forPasteboardType: UTType.rtf.identifier) { found[GLIDE_CLIP_RTF] = d }
        if let d = pb.data(forPasteboardType: UTType.png.identifier) ?? pb.image?.pngData() { found[GLIDE_CLIP_PNG] = d }
        return limit(found)
    }

    /// The items in the PC's order of preference, leaving out what doesn't fit in one message.
    private static func limit(_ found: [Int: Data]) -> [(kind: UInt32, data: Data)] {
        var total = 0
        var out: [(kind: UInt32, data: Data)] = []
        for kind in found.keys.sorted() {
            guard let d = found[kind], !d.isEmpty, total + d.count <= maxBytes else { continue }
            total += d.count
            out.append((UInt32(kind), d))
        }
        return out
    }

    private static func decodeBase64(_ s: String) -> Data? {
        if let d = Data(base64Encoded: s) { return d }
        // Accept URL-safe / unpadded base64 defensively as well.
        var std = s.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        let rem = std.count % 4
        if rem > 0 { std += String(repeating: "=", count: 4 - rem) }
        return Data(base64Encoded: std)
    }
}
