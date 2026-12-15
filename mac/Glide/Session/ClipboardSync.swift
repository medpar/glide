import AppKit
import GlideCore
import UniformTypeIdentifiers

/// Keeps the Mac and PC clipboards in step (text, HTML, RTF, images).
final class ClipboardSync {
    var mode: ClipboardMode
    /// Sends clipboard items straight to the Rust core in binary (main thread).
    var sendItems: (([(kind: UInt32, data: Data)]) -> Void)?
    /// The PC takes files (its files tunnel is open).
    var filesAvailable = false
    /// Copies files onto the PC's clipboard, then calls back to paste.
    var onPasteFiles: (([URL], @escaping () -> Void) -> Void)?
    /// Files copied on this Mac, sent to the PC only when pasted there.
    private var pendingFiles: [URL]?

    private let pb: NSPasteboard
    private var lastChange: Int
    private var timer: Timer?
    private var inflightCount: Int?
    private var pasteWaiters: [() -> Void] = []
    /// Under the relay's 32 MiB limit on a message.
    private static let maxBytes = 30 << 20
    private static let work = DispatchQueue(label: "glide.clipboard", qos: .userInitiated)
    private static let concealedTypes: [NSPasteboard.PasteboardType] = [
        NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType"),
        NSPasteboard.PasteboardType("com.agilebits.onepassword"),
    ]

    /// What the Mac clipboard holds, as it goes to the PC.
    private enum Content {
        case items([(kind: UInt32, data: Data)])
        /// A picture still to be made into PNG, off the main thread.
        case picture(Data)
        /// A picture file copied in Finder, read off the main thread; its name
        /// goes instead if it can't be read.
        case pictureFile(URL, orElse: [(kind: UInt32, data: Data)])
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
        let t = Timer(timeInterval: 0.10, repeats: true) { [weak self] _ in self?.poll() }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    func stop() {
        timer?.invalidate()
        timer = nil
        inflightCount = nil
        let waiters = pasteWaiters
        pasteWaiters.removeAll()
        waiters.forEach { $0() }
    }

    /// Ensures any brand-new Mac clipboard content (e.g. a screenshot taken
    /// moments before pressing ⌘V) has been sent before Windows receives Ctrl+V.
    /// Returns `true` if `proceed` was deferred; returns `false` when nothing
    /// needed flushing and the caller should send Ctrl+V immediately.
    func flushBeforePaste(_ proceed: @escaping () -> Void) -> Bool {
        guard mode.sendsLocal else { return false }
        let changed = pb.changeCount != lastChange
        if changed {
            poll()
        }
        if let urls = pendingFiles, let paste = onPasteFiles {
            // Once there, the files stay on the PC's clipboard for later pastes.
            pendingFiles = nil
            paste(urls, proceed)
            return true
        }
        if inflightCount != nil {
            var fired = false
            let run = {
                guard !fired else { return }
                fired = true
                // Brief grace period for the PC to write the PNG/DIB to Win32 clipboard.
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.045, execute: proceed)
            }
            pasteWaiters.append(run)
            // Never stall typing if a huge image takes too long.
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.45, execute: run)
            return true
        }
        if changed {
            // We just sent the new clipboard item; give the PC a moment to commit it
            // before Ctrl+V arrives in Word.
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.045, execute: proceed)
            return true
        }
        return false
    }

    /// The pasteboard was just written by this session (files from the PC).
    func noteOwnChange() {
        lastChange = pb.changeCount
        pendingFiles = nil
    }

    func poll() {
        let count = pb.changeCount
        guard count != lastChange else { return }
        lastChange = count
        pendingFiles = nil
        guard mode.sendsLocal, let content = readLocal() else { return }
        switch content {
        case let .items(items):
            if !items.isEmpty { sendItems?(items) }
        case let .picture(data):
            sendPicture(count, orElse: []) { ClipboardSync.png(from: data) }
        case let .pictureFile(url, fallback):
            sendPicture(count, orElse: fallback) { ClipboardSync.png(fromFile: url) }
        }
    }

    /// Makes the PNG in the background and sends it if the clipboard hasn't
    /// changed meanwhile.
    private func sendPicture(_ count: Int, orElse fallback: [(kind: UInt32, data: Data)], _ make: @escaping () -> Data?) {
        inflightCount = count
        ClipboardSync.work.async { [weak self] in
            var items = fallback
            if let png = make(), !png.isEmpty, png.count <= ClipboardSync.maxBytes {
                items = [(UInt32(GLIDE_CLIP_PNG), png)]
            }
            DispatchQueue.main.async {
                guard let self else { return }
                if self.inflightCount == count { self.inflightCount = nil }
                if !items.isEmpty, self.lastChange == count, self.mode.sendsLocal {
                    self.sendItems?(items)
                }
                let waiters = self.pasteWaiters
                self.pasteWaiters.removeAll()
                waiters.forEach { $0() }
            }
        }
    }

    private func readLocal() -> Content? {
        // Skip concealed items such as passwords from password managers.
        if let types = pb.types, Self.concealedTypes.contains(where: { types.contains($0) }) { return nil }
        var items: [(kind: UInt32, data: Data)] = []
        var total = 0
        func add(_ kind: Int, _ data: Data?) {
            guard let data, !data.isEmpty, total + data.count <= ClipboardSync.maxBytes else { return }
            total += data.count
            items.append((UInt32(kind), data))
        }

        // Files copied in Finder go to the PC when pasted there, except one
        // picture (such as a saved screenshot), which goes as the picture.
        if filesAvailable, let urls = pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL],
           !urls.isEmpty, pictureFileURL() == nil {
            pendingFiles = urls
            return nil
        }
        // A picture file copied in Finder (such as a saved screenshot) goes
        // across as the picture rather than its filename.
        if let url = pictureFileURL() {
            if let s = pb.string(forType: .string), !s.isEmpty { add(GLIDE_CLIP_TEXT, Data(s.utf8)) }
            return .pictureFile(url, orElse: items)
        }

        let hasRtf = pb.types?.contains(.rtf) == true
        // Screenshots (⌃⌘⇧4, ⌘⇧5), Copy Image in browsers, Preview, Slack…
        // Check PNG before plain text when RTF is absent, since some Mac apps
        // attach a filename or URL in `.string` alongside the copied PNG image.
        if !hasRtf, let png = pb.data(forType: .png), !png.isEmpty {
            add(GLIDE_CLIP_PNG, png)
            return .items(items)
        }

        if let s = pb.string(forType: .string), !s.isEmpty {
            add(GLIDE_CLIP_TEXT, Data(s.utf8))
            add(GLIDE_CLIP_HTML, pb.data(forType: .html))
            add(GLIDE_CLIP_RTF, pb.data(forType: .rtf))
            return .items(items)
        }

        if let png = pb.data(forType: .png), !png.isEmpty {
            add(GLIDE_CLIP_PNG, png)
            return .items(items)
        }
        if let data = pb.data(forType: .tiff)
            ?? pb.data(forType: NSPasteboard.PasteboardType(UTType.jpeg.identifier))
            ?? pb.data(forType: NSPasteboard.PasteboardType(UTType.heic.identifier))
            ?? pb.data(forType: NSPasteboard.PasteboardType(UTType.webP.identifier))
            ?? pb.data(forType: .pdf) {
            return .picture(data)
        }
        add(GLIDE_CLIP_HTML, pb.data(forType: .html))
        add(GLIDE_CLIP_RTF, pb.data(forType: .rtf))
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

    /// Any picture AppKit reads (PNG, TIFF, JPEG, HEIC, WebP, PDF…) as PNG.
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

    private static func decodeBase64(_ s: String) -> Data? {
        if let d = Data(base64Encoded: s) { return d }
        // Accept URL-safe / unpadded base64 defensively as well.
        var std = s.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        let rem = std.count % 4
        if rem > 0 { std += String(repeating: "=", count: 4 - rem) }
        return Data(base64Encoded: std)
    }

    /// Main thread.
    func applyRemote(_ event: ClipboardEvent) {
        guard mode.receivesRemote else { return }
        var types: [NSPasteboard.PasteboardType: Data] = [:]
        for item in event.items {
            guard let data = Self.decodeBase64(item.data), !data.isEmpty else { continue }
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
