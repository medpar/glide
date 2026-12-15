import AppKit

/// Keeps the Mac and PC clipboards in step (text, HTML, RTF, images).
final class ClipboardSync {
    var mode: ClipboardMode
    var send: (([String: Any]) -> Void)?

    private let pb = NSPasteboard.general
    private var lastChange: Int
    private var timer: Timer?
    private static let maxBytes = 32 << 20

    init(mode: ClipboardMode) {
        self.mode = mode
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
        guard mode.sendsLocal, let items = readLocal(), !items.isEmpty else { return }
        send?(["clipboard": items])
    }

    private func readLocal() -> [[String: String]]? {
        // Skip concealed items such as passwords from password managers.
        if pb.types?.contains(NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")) == true { return nil }
        var items: [[String: String]] = []
        var total = 0
        func add(_ kind: String, _ data: Data?) {
            guard let data, !data.isEmpty, total + data.count <= ClipboardSync.maxBytes else { return }
            total += data.count
            items.append(["kind": kind, "data": data.base64EncodedString()])
        }
        if let s = pb.string(forType: .string) { add("text", Data(s.utf8)) }
        add("html", pb.data(forType: .html))
        add("rtf", pb.data(forType: .rtf))
        if items.isEmpty {
            if let png = pb.data(forType: .png) {
                add("png", png)
            } else if let tiff = pb.data(forType: .tiff), let rep = NSBitmapImageRep(data: tiff) {
                add("png", rep.representation(using: .png, properties: [:]))
            }
        }
        return items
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
