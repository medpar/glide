import Foundation
import GlideCore

struct CursorImage {
    let id: UInt64
    let rgba: Data
    let width: Int
    let height: Int
    let hotX: Int
    let hotY: Int
}

/// Receives session events. JSON events arrive on the main queue; video,
/// cursor and audio arrive on Glide's network threads.
protocol RemoteSessionDelegate: AnyObject {
    func sessionStatus(stage: String, wrong: Bool)
    func sessionConnected(_ event: ConnectedEvent)
    func sessionHostInfo(_ info: HostInfo)
    func sessionClipboard(_ event: ClipboardEvent)
    func sessionStats(_ stats: ClientStats)
    func sessionPath(_ path: PathKind)
    func sessionEnded(_ error: SessionError)

    func sessionVideo(_ info: GlideVideoInfo, _ data: UnsafeBufferPointer<UInt8>)
    func sessionCursor(id: UInt64, visible: Bool, image: CursorImage?)
}

/// One connection to a PC, wrapping the Rust core's C API.
final class RemoteSession {
    private final class Box {
        weak var owner: RemoteSession?
    }

    private var handle: OpaquePointer?
    private let box: Unmanaged<Box>
    weak var delegate: RemoteSessionDelegate?
    private var moveSeq: UInt16 = 0
    private let inputLock = NSLock()

    init(config: [String: Any], delegate: RemoteSessionDelegate) {
        self.delegate = delegate
        let b = Box()
        box = Unmanaged.passRetained(b)
        b.owner = self

        var cbs = GlideCallbacks()
        cbs.ctx = box.toOpaque()
        cbs.on_event = { ctx, kind, json in
            guard let ctx, let json else { return }
            let box = Unmanaged<Box>.fromOpaque(ctx).takeUnretainedValue()
            let data = Data(bytes: json, count: strlen(json))
            DispatchQueue.main.async { box.owner?.handleEvent(kind, data) }
        }
        cbs.on_video = { ctx, info, data, len in
            guard let ctx, let info, let data else { return }
            let box = Unmanaged<Box>.fromOpaque(ctx).takeUnretainedValue()
            box.owner?.delegate?.sessionVideo(info.pointee, UnsafeBufferPointer(start: data, count: len))
        }
        cbs.on_cursor = { ctx, id, visible, rgba, w, h, hx, hy in
            guard let ctx else { return }
            let box = Unmanaged<Box>.fromOpaque(ctx).takeUnretainedValue()
            var image: CursorImage?
            if let rgba, w > 0, h > 0 {
                image = CursorImage(id: id, rgba: Data(bytes: rgba, count: Int(w * h * 4)), width: Int(w), height: Int(h), hotX: Int(hx), hotY: Int(hy))
            }
            box.owner?.delegate?.sessionCursor(id: id, visible: visible, image: image)
        }

        let json = (try? JSONSerialization.data(withJSONObject: config)).flatMap { String(data: $0, encoding: .utf8) } ?? "{}"
        handle = json.withCString { glide_connect($0, cbs) }
    }

    deinit {
        close()
    }

    private var audio: AudioPlayer?

    /// Plays the PC's sound on this Mac. Main thread only.
    func startAudio() {
        guard audio == nil, let h = handle else { return }
        let player = AudioPlayer(handle: h)
        player.start()
        audio = player
    }

    var audioStats: GlideAudioStats { handle.map { glide_audio_stats($0) } ?? GlideAudioStats() }

    /// Ends the session and guarantees no callback runs afterwards. Main thread only.
    func close() {
        guard let h = handle else { return }
        audio?.stop()
        audio = nil
        handle = nil
        glide_free(h)
        box.release()
    }

    private func handleEvent(_ kind: UInt32, _ data: Data) {
        guard let delegate else { return }
        let dec = JSONDecoder()
        switch Int(kind) {
        case GLIDE_EV_STATUS:
            if let o = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                delegate.sessionStatus(stage: o["stage"] as? String ?? "", wrong: o["wrong"] as? Bool ?? false)
            }
        case GLIDE_EV_CONNECTED:
            if let e = try? dec.decode(ConnectedEvent.self, from: data) { delegate.sessionConnected(e) }
        case GLIDE_EV_HOST_INFO:
            if let e = try? dec.decode(HostInfo.self, from: data) { delegate.sessionHostInfo(e) }
        case GLIDE_EV_CLIPBOARD:
            if let e = try? dec.decode(ClipboardEvent.self, from: data) { delegate.sessionClipboard(e) }
        case GLIDE_EV_STATS:
            if let e = try? dec.decode(ClientStats.self, from: data) { delegate.sessionStats(e) }
        case GLIDE_EV_PATH:
            if let o = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                delegate.sessionPath(PathKind(o["path"] as? String ?? ""))
            }
        case GLIDE_EV_DISCONNECTED:
            let o = (try? JSONSerialization.jsonObject(with: data) as? [String: Any]) ?? [:]
            delegate.sessionEnded(SessionError(code: o["code"] as? String ?? "lost", message: o["message"] as? String))
        default:
            break
        }
    }

    // MARK: Input (any thread)

    func password(_ pw: String) {
        guard let h = handle else { return }
        pw.withCString { glide_password(h, $0) }
    }

    func mouseMove(x: UInt16, y: UInt16) {
        guard let h = handle else { return }
        inputLock.lock()
        moveSeq &+= 1
        let seq = moveSeq
        inputLock.unlock()
        glide_mouse_move(h, x, y, seq)
    }

    func mouseButton(_ button: UInt8, down: Bool, x: UInt16, y: UInt16) {
        guard let h = handle else { return }
        glide_mouse_button(h, button, down, x, y)
    }

    func wheel(dx: Int16, dy: Int16) {
        guard let h = handle else { return }
        glide_wheel(h, dx, dy)
    }

    func key(_ scancode: UInt16, down: Bool) {
        guard let h = handle else { return }
        glide_key(h, scancode, down)
    }

    func text(_ s: String) {
        guard let h = handle, !s.isEmpty else { return }
        s.withCString { glide_text(h, $0) }
    }

    func releaseAll() {
        guard let h = handle else { return }
        glide_release_all(h)
    }

    func lockKeys(caps: Bool, num: Bool) {
        guard let h = handle else { return }
        glide_lock_keys(h, caps, num)
    }

    func command(_ cmd: [String: Any]) {
        guard let h = handle,
              let data = try? JSONSerialization.data(withJSONObject: cmd),
              let s = String(data: data, encoding: .utf8) else { return }
        s.withCString { glide_command(h, $0) }
    }

    /// Sends clipboard items directly in binary (no JSON/base64 copies).
    func sendClipboard(_ items: [(kind: UInt32, data: Data)]) {
        guard let h = handle, !items.isEmpty else { return }
        // Pin every Data buffer alive for the duration of the synchronous FFI call.
        var cItems = [GlideClipItem]()
        cItems.reserveCapacity(items.count)
        func run(_ index: Int) {
            if index == items.count {
                cItems.withUnsafeBufferPointer { buf in
                    glide_send_clipboard(h, buf.baseAddress, buf.count)
                }
                return
            }
            let item = items[index]
            item.data.withUnsafeBytes { raw in
                let ptr = raw.bindMemory(to: UInt8.self).baseAddress
                cItems.append(GlideClipItem(kind: item.kind, data: ptr, len: item.data.count))
                run(index + 1)
            }
        }
        run(0)
    }

    func disconnect() {
        guard let h = handle else { return }
        glide_disconnect(h)
    }
}
