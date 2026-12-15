import AppKit
import Combine
import Foundation
import GlideCore

// MARK: - Secrets

/// This Mac's identity key and the optional Windows sign-in, kept in files only
/// this user can read (like SSH keys). Keychain items would be tied to the exact
/// build that saved them: without an Apple team ID, every update would have to
/// ask for the Mac's password before Glide could use them again.
enum Secrets {
    private static let dir: URL = {
        let d = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Glide/Secrets", isDirectory: true)
        try? FileManager.default.createDirectory(at: d, withIntermediateDirectories: true)
        try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: d.path)
        return d
    }()

    static func get(_ name: String) -> String? {
        guard let data = try? Data(contentsOf: dir.appendingPathComponent(name)) else { return nil }
        return String(data: data, encoding: .utf8).flatMap { $0.isEmpty ? nil : $0 }
    }

    static func set(_ name: String, _ value: String?) {
        let url = dir.appendingPathComponent(name)
        guard let value, !value.isEmpty else {
            try? FileManager.default.removeItem(at: url)
            return
        }
        do {
            try Data(value.utf8).write(to: url, options: .atomic)
            try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
        } catch {
            NSLog("Glide: could not save \(name): \(error.localizedDescription)")
        }
    }
}

// MARK: - Preferences

enum KeyboardMode: String, CaseIterable, Identifiable {
    case mac, pc
    var id: String { rawValue }
    var title: String {
        switch self {
        case .mac: "Mac shortcuts"
        case .pc: "PC keyboard"
        }
    }
    var detail: String {
        switch self {
        case .mac: "⌘C, ⌘V and other Mac shortcuts work on the PC. ⌘ on its own opens Start."
        case .pc: "Keys are sent as they are. ⌘ is the Windows key and ⌥ is Alt."
        }
    }
}

enum Prefs {
    static let d = UserDefaults.standard

    static var deviceName: String {
        get { d.string(forKey: "deviceName").flatMap { $0.isEmpty ? nil : $0 } ?? (Host.current().localizedName ?? "Mac") }
        set { d.set(newValue, forKey: "deviceName") }
    }
    static var relayOverride: String?
    static var identityOverride: String?
    /// Test runs pass the Windows sign-in on the command line instead.
    static var unlockSecretOverride: String?

    static var relay: String {
        get { relayOverride ?? d.string(forKey: "relay").flatMap { $0.isEmpty ? nil : $0 } ?? String(cString: glide_default_relay()) }
        set { d.set(newValue, forKey: "relay") }
    }
    static var keyboardMode: KeyboardMode {
        get { KeyboardMode(rawValue: d.string(forKey: "keyboardMode") ?? "") ?? .mac }
        set { d.set(newValue.rawValue, forKey: "keyboardMode") }
    }
    static var allowDirect: Bool {
        get { d.object(forKey: "allowDirect") as? Bool ?? true }
        set { d.set(newValue, forKey: "allowDirect") }
    }
    /// Pinch on the trackpad sends Ctrl + wheel.
    static var pinchToZoom: Bool {
        get { d.object(forKey: "pinchToZoom") as? Bool ?? true }
        set { d.set(newValue, forKey: "pinchToZoom") }
    }
    /// Three-finger swipes open Task View and switch virtual desktops.
    static var swipeGestures: Bool {
        get { d.object(forKey: "swipeGestures") as? Bool ?? true }
        set { d.set(newValue, forKey: "swipeGestures") }
    }
    static var preferHEVC: Bool {
        get { d.object(forKey: "preferHEVC") as? Bool ?? true }
        set { d.set(newValue, forKey: "preferHEVC") }
    }
    static var showThumbnails: Bool {
        get { d.object(forKey: "showThumbnails") as? Bool ?? true }
        set { d.set(newValue, forKey: "showThumbnails") }
    }
    static var gridView: Bool {
        get { d.object(forKey: "gridView") as? Bool ?? true }
        set { d.set(newValue, forKey: "gridView") }
    }
    /// 0 = automatic.
    static var maxBitrateKbps: Int {
        get { d.integer(forKey: "maxBitrateKbps") }
        set { d.set(newValue, forKey: "maxBitrateKbps") }
    }
    /// Whether Glide has asked for Accessibility access, which lets ⌘ arrow
    /// keys reach the PC in full screen before other apps' shortcuts.
    static var askedForAccessibility: Bool {
        get { d.bool(forKey: "askedForAccessibility") }
        set { d.set(newValue, forKey: "askedForAccessibility") }
    }
    static var autoReconnect: Bool {
        get { d.object(forKey: "autoReconnect") as? Bool ?? true }
        set { d.set(newValue, forKey: "autoReconnect") }
    }

    /// This Mac's long-term identity, created on first use.
    static var identity: String {
        if let o = identityOverride { return o }
        if let id = Secrets.get("device-identity") { return id }
        let p = glide_generate_identity()!
        let id = String(cString: p)
        glide_string_free(p)
        Secrets.set("device-identity", id)
        return id
    }
}

// MARK: - Saved PCs

final class PCStore: ObservableObject {
    static let shared = PCStore()

    @Published private(set) var pcs: [PC] = []
    @Published private(set) var online: [String: Bool] = [:]
    @Published private(set) var thumbnailVersion = 0
    /// PCs with a live session window.
    @Published var active: Set<UUID> = []

    private let dir: URL
    private var pollTimer: Timer?
    /// Snapshot rendering uses sample data and never writes.
    private var readOnly = false
    private var sampleThumbnails: [UUID: NSImage] = [:]

    private init() {
        dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("Glide", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir.appendingPathComponent("Thumbnails"), withIntermediateDirectories: true)
        let dec = JSONDecoder()
        dec.dateDecodingStrategy = .iso8601
        if let data = try? Data(contentsOf: file) {
            if let list = try? dec.decode([PC].self, from: data) {
                pcs = list
            } else {
                // Never lose the list: keep the unreadable file aside.
                NSLog("Glide: could not read pcs.json; kept as pcs.unreadable.json")
                try? FileManager.default.removeItem(at: dir.appendingPathComponent("pcs.unreadable.json"))
                try? FileManager.default.copyItem(at: file, to: dir.appendingPathComponent("pcs.unreadable.json"))
            }
        }
    }

    private var file: URL { dir.appendingPathComponent("pcs.json") }

    /// The saved PCs, read without the store (for `--ssh-proxy`).
    static func saved() -> [PC] {
        let file = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Glide/pcs.json")
        let dec = JSONDecoder()
        dec.dateDecodingStrategy = .iso8601
        return (try? Data(contentsOf: file)).flatMap { try? dec.decode([PC].self, from: $0) } ?? []
    }

    private func save() {
        guard !readOnly else { return }
        let enc = JSONEncoder()
        enc.outputFormatting = [.prettyPrinted, .sortedKeys]
        enc.dateEncodingStrategy = .iso8601
        if let data = try? enc.encode(pcs) {
            try? data.write(to: file, options: .atomic)
        }
        SSH.sync(pcs)
    }

    /// Glide's entries in ~/.ssh/config, for PCs saved by an older version.
    func syncSSH() {
        guard !readOnly else { return }
        SSH.sync(pcs)
    }

    func pc(_ id: UUID) -> PC? { pcs.first { $0.id == id } }

    func upsert(_ pc: PC) {
        if let i = pcs.firstIndex(where: { $0.id == pc.id }) {
            pcs[i] = pc
        } else {
            pcs.append(pc)
            refreshStatus(of: [pc])
        }
        save()
    }

    func update(_ id: UUID, _ change: (inout PC) -> Void) {
        guard let i = pcs.firstIndex(where: { $0.id == id }) else { return }
        change(&pcs[i])
        save()
    }

    func remove(_ id: UUID) {
        pcs.removeAll { $0.id == id }
        Secrets.set("unlock-\(id.uuidString)", nil)
        try? FileManager.default.removeItem(at: thumbnailURL(id))
        save()
    }

    func duplicateHost(_ hostID: String, except: UUID?) -> PC? {
        pcs.first { $0.hostID == hostID && $0.id != except }
    }

    // Windows sign-in secret used to unlock the PC.
    func unlockSecret(_ id: UUID) -> String? { Prefs.unlockSecretOverride ?? Secrets.get("unlock-\(id.uuidString)") }
    func setUnlockSecret(_ id: UUID, _ secret: String?) { Secrets.set("unlock-\(id.uuidString)", secret) }

    // MARK: Thumbnails

    func thumbnailURL(_ id: UUID) -> URL { dir.appendingPathComponent("Thumbnails/\(id.uuidString).png") }

    func thumbnail(_ id: UUID) -> NSImage? {
        if readOnly { return sampleThumbnails[id] }
        return NSImage(contentsOf: thumbnailURL(id))
    }

    func useSampleData(_ list: [PC], online: [String: Bool], thumbnails: [UUID: NSImage]) {
        stopPolling()
        readOnly = true
        pcs = list
        self.online = online
        sampleThumbnails = thumbnails
    }

    func saveThumbnail(_ id: UUID, _ image: CGImage) {
        let rep = NSBitmapImageRep(cgImage: image)
        if let png = rep.representation(using: .png, properties: [:]) {
            try? png.write(to: thumbnailURL(id), options: .atomic)
            DispatchQueue.main.async { self.thumbnailVersion += 1 }
        }
    }

    // MARK: Online status

    func startPolling() {
        guard pollTimer == nil, !readOnly else { return }
        refreshStatus(of: pcs)
        pollTimer = Timer.scheduledTimer(withTimeInterval: 20, repeats: true) { [weak self] _ in
            guard let self else { return }
            self.refreshStatus(of: self.pcs)
        }
    }

    func stopPolling() {
        pollTimer?.invalidate()
        pollTimer = nil
    }

    func refreshStatus(of list: [PC]) {
        let relay = Prefs.relay.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        for pc in list {
            guard let url = URL(string: "\(relay)/v1/h/\(pc.hostID)/status") else { continue }
            var req = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 8)
            req.setValue("Glide/\(String(cString: glide_version()))", forHTTPHeaderField: "User-Agent")
            URLSession.shared.dataTask(with: req) { data, _, _ in
                let isOnline = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }?["online"] as? Bool
                DispatchQueue.main.async {
                    if let isOnline { self.online[pc.hostID] = isOnline }
                }
            }.resume()
        }
    }
}
