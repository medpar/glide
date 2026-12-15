import Foundation
import GlideCore

/// The files tunnel to a PC (Glide 1.3.0 and later on the PC): drops,
/// pastes, the PC's copied files, and Mac folders shown as a PC drive.
/// Events arrive on the main queue.
final class FilesSession {
    enum Event {
        case open
        case progress(xfer: UInt32, sent: Int64, total: Int64)
        case done(xfer: UInt32, place: String)
        case fetched(xfer: UInt32, paths: [URL])
        case failed(xfer: UInt32, reason: String)
        /// Files copied on the PC (token 0 or no entries: none any more), and their total size.
        case clipboard(token: UInt64, names: [String], size: Int64)
        case shared(drive: String?, error: String?)
        case closed(reason: String)
    }

    private final class Box {
        var onEvent: ((Event) -> Void)?
    }

    private var handle: OpaquePointer?
    private let box: Unmanaged<Box>

    init(config: [String: Any], onEvent: @escaping (Event) -> Void) {
        let b = Box()
        b.onEvent = onEvent
        box = Unmanaged.passRetained(b)
        let json = (try? JSONSerialization.data(withJSONObject: config)).flatMap { String(data: $0, encoding: .utf8) } ?? "{}"
        handle = json.withCString {
            glide_files_open($0, box.toOpaque()) { ctx, json in
                guard let ctx, let json else { return }
                let box = Unmanaged<Box>.fromOpaque(ctx).takeUnretainedValue()
                let data = Data(bytes: json, count: strlen(json))
                guard let e = FilesSession.parse(data) else { return }
                DispatchQueue.main.async { box.onEvent?(e) }
            }
        }
    }

    deinit { close() }

    private static func parse(_ data: Data) -> Event? {
        guard let o = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        let xfer = UInt32(truncatingIfNeeded: (o["xfer"] as? NSNumber)?.int64Value ?? 0)
        switch o["event"] as? String {
        case "open": return .open
        case "progress":
            return .progress(xfer: xfer, sent: (o["sent"] as? NSNumber)?.int64Value ?? 0, total: (o["total"] as? NSNumber)?.int64Value ?? 0)
        case "done": return .done(xfer: xfer, place: o["place"] as? String ?? "")
        case "fetched": return .fetched(xfer: xfer, paths: (o["paths"] as? [String] ?? []).map { URL(fileURLWithPath: $0) })
        case "failed": return .failed(xfer: xfer, reason: o["reason"] as? String ?? "")
        case "clipboard":
            let entries = o["entries"] as? [[String: Any]] ?? []
            let size = entries.reduce(Int64(0)) { $0 + (($1["size"] as? NSNumber)?.int64Value ?? 0) }
            return .clipboard(token: (o["token"] as? NSNumber)?.uint64Value ?? 0, names: entries.compactMap { $0["path"] as? String }, size: size)
        case "shared": return .shared(drive: o["drive"] as? String, error: o["error"] as? String)
        case "closed": return .closed(reason: o["reason"] as? String ?? "")
        default: return nil
        }
    }

    /// Sends files and folders: dropped where the PC's pointer is, or onto its clipboard.
    @discardableResult
    func send(_ urls: [URL], paste: Bool) -> UInt32 {
        guard let h = handle,
              let data = try? JSONSerialization.data(withJSONObject: urls.map(\.path)),
              let json = String(data: data, encoding: .utf8) else { return 0 }
        return json.withCString { glide_files_send(h, $0, paste ? 1 : 0) }
    }

    @discardableResult
    func fetch(token: UInt64, into folder: URL) -> UInt32 {
        guard let h = handle else { return 0 }
        return folder.path.withCString { glide_files_fetch(h, token, $0) }
    }

    func share(label: String, folders: [SharedFolder]) {
        guard let h = handle else { return }
        let list = folders.map { ["name": $0.name, "path": $0.path, "read_only": $0.readOnly] as [String: Any] }
        guard let data = try? JSONSerialization.data(withJSONObject: list), let json = String(data: data, encoding: .utf8) else { return }
        label.withCString { l in json.withCString { glide_files_share(h, l, $0) } }
    }

    func cancel(_ xfer: UInt32) {
        guard let h = handle else { return }
        glide_files_cancel(h, xfer)
    }

    /// No event arrives after this returns. Main thread.
    func close() {
        guard let h = handle else { return }
        handle = nil
        glide_files_free(h)
        box.takeUnretainedValue().onEvent = nil
        box.release()
    }
}
