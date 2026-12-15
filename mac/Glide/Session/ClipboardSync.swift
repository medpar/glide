import AppKit
import UniformTypeIdentifiers

/// Keeps the Mac and PC clipboards in step (text, HTML, RTF, images).
final class ClipboardSync {
    var mode: ClipboardMode
    var send: (([String: Any]) -> Void)?

    private let pb: NSPasteboard
    private var lastChange: Int
    private var timer: Timer?
    /// Under the relay's 32 MiB limit on a message.
    private static let maxBytes = 30 << 20
    private static let work = DispatchQueue(label: "glide.clipboard", qos: .userInitiated)

    /// What the Mac clipboard holds, as it goes to the PC.
    private enum Content {
        case items([[String: String]])
        /// A picture still to be made into PNG, off the main thread.
        case picture(Data)
        /// A picture file copied in Finder, read off the main thread; its name
        /// goes instead if it can't be read.
        case pictureFile(URL, orElse: [[String: String]])
    }

    init(mode: ClipboardMode, pasteboard: NSPasteboard = .general) {
        self.mode = mode
        pb = pasteboard
        lastChange = pb.changeCount
    }

    func start() {
        stop()
        // Offer what's on the Mac clipboard when the session starts.
        lastChange = -1
        poll()
        let t = Timer(timeInterval: 0.25, repeats: true) { [weak self] _ in self?.poll() }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    func poll() {
        let count = pb.changeCount
        guard count != lastChange else { return }
        lastChange = count
        guard mode.sendsLocal, let content = readLocal() else { return }
        switch content {
        case let .items(items):
            if !items.isEmpty { send?(["clipboard": items]) }
        case let .picture(data):
            sendPicture(count, orElse: []) { ClipboardSync.png(from: data) }
        case let .pictureFile(url, fallback):
            sendPicture(count, orElse: fallback) { ClipboardSync.png(fromFile: url) }
        }
    }

    /// Makes the PNG in the background and sends it if the clipboard hasn't
    /// changed meanwhile.
    private func sendPicture(_ count: Int, orElse fallback: [[String: String]], _ make: @escaping () -> Data?) {
        ClipboardSync.work.async { [weak self] in
            var items = fallback
            if let png = make(), png.count <= ClipboardSync.maxBytes {
                items = [["kind": "png", "data": png.base64EncodedString()]]
            }
            DispatchQueue.main.async {
                guard let self, !items.isEmpty, self.lastChange == count, self.mode.sendsLocal else { return }
                self.send?(["clipboard": items])
            }
        }
    }

    private func readLocal() -> Content? {
        // Skip concealed items such as passwords from password managers.
        if pb.types?.contains(NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")) == true { return nil }
        var items: [[String: String]] = []
        var total = 0
        func add(_ kind: String, _ data: Data?) {
            guard let data, !data.isEmpty, total + data.count <= ClipboardSync.maxBytes else { return }
            total += data.count
            items.append(["kind": kind, "data": data.base64EncodedString()])
        }
        if let s = pb.string(forType: .string), !s.isEmpty {
            add("text", Data(s.utf8))
            add("html", pb.data(forType: .html))
            add("rtf", pb.data(forType: .rtf))
            // A picture file copied in Finder, such as a saved screenshot, goes
            // across as the picture rather than its name.
            if let url = pictureFileURL() { return .pictureFile(url, orElse: items) }
            return .items(items)
        }
        if let url = pictureFileURL() { return .pictureFile(url, orElse: []) }
        // A picture: a screenshot copied with ⌃, Copy Image in a browser…
        if let png = pb.data(forType: .png) {
            add("png", png)
            return .items(items)
        }
        if let data = pb.data(forType: .tiff) ?? pb.data(forType: NSPasteboard.PasteboardType(UTType.jpeg.identifier))
            ?? pb.data(forType: NSPasteboard.PasteboardType(UTType.heic.identifier)) ?? pb.data(forType: .pdf) {
            return .picture(data)
        }
        add("html", pb.data(forType: .html))
        add("rtf", pb.data(forType: .rtf))
        return .items(items)
    }

    /// The file when the clipboard holds one picture file. Judged by its name:
    /// the file itself is only read in the background, as macOS may first ask
    /// whether Glide can open that folder.
    private func pictureFileURL() -> URL? {
        guard let urls = pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL],
              urls.count == 1, let url = urls.first,
              UTType(filenameExtension: url.pathExtension)?.conforms(to: .image) == true
        else { return nil }
        return url
    }

    private static func png(fromFile url: URL) -> Data? {
        guard let size = try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize, size <= 4 * maxBytes,
              let data = try? Data(contentsOf: url)
        else { return nil }
        return png(from: data)
    }

    /// Any picture AppKit reads (PNG, TIFF, JPEG, HEIC, PDF…) as PNG.
    private static func png(from data: Data) -> Data? {
        if data.starts(with: [0x89, 0x50, 0x4E, 0x47]) { return data }
        if let rep = NSBitmapImageRep(data: data), let png = rep.representation(using: .png, properties: [:]) {
            return png
        }
        // Vector pictures: drawn at twice their size, as on a Retina screen.
        guard let image = NSImage(data: data), image.size.width > 0, image.size.height > 0,
              let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(image.size.width * 2),
                                         pixelsHigh: Int(image.size.height * 2), bitsPerSample: 8, samplesPerPixel: 4,
                                         hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)
        else { return nil }
        rep.size = image.size
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        image.draw(in: NSRect(origin: .zero, size: image.size))
        NSGraphicsContext.restoreGraphicsState()
        return rep.representation(using: .png, properties: [:])
    }

    /// Main thread.
    func applyRemote(_ event: ClipboardEvent) {
        guard mode.receivesRemote else { return }
        var types: [NSPasteboard.PasteboardType: Data] = [:]
        for item in event.items {
            guard let data = Data(base64Encoded: item.data) else { continue }
            switch item.kind {
            case "text": types[.string] = data
            case "html": types[.html] = data
            case "rtf": types[.rtf] = data
            case "png": types[.png] = data
            default: break
            }
        }
        guard !types.isEmpty else { return }
        pb.clearContents()
        pb.declareTypes(Array(types.keys), owner: nil)
        for (t, d) in types {
            if t == .string {
                pb.setString(String(decoding: d, as: UTF8.self), forType: .string)
            } else {
                pb.setData(d, forType: t)
            }
        }
        lastChange = pb.changeCount
    }
}
