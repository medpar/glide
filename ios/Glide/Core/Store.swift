import Combine
import Foundation
import GlideCore
import Security
import UIKit

// MARK: - Device

enum Device {
    /// "iPhone" or "iPad", for text such as "On this iPhone".
    static let model = UIDevice.current.userInterfaceIdiom == .pad ? "iPad" : "iPhone"
    /// As the PC shows it: "iOS 18.2" or "iPadOS 18.2".
    static let os = "\(UIDevice.current.systemName) \(UIDevice.current.systemVersion)"
}

// MARK: - Keychain

/// This device's identity key and the PCs' passwords, in the iOS Keychain,
/// never synced and readable once the phone has been unlocked after a restart.
enum Keychain {
    private static let service = "io.github.medpar.glide.ios"

    private static func query(_ account: String) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: account]
    }

    static func get(_ account: String) -> String? {
        var q = query(account)
        q[kSecReturnData] = true
        q[kSecMatchLimit] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let data = out as? Data else { return nil }
        return String(data: data, encoding: .utf8).flatMap { $0.isEmpty ? nil : $0 }
    }

    static func set(_ account: String, _ value: String?) {
        SecItemDelete(query(account) as CFDictionary)
        guard let value, !value.isEmpty else { return }
        var q = query(account)
        q[kSecValueData] = Data(value.utf8)
        q[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(q as CFDictionary, nil)
        if status != errSecSuccess { NSLog("Glide: could not save \(account) in the keychain (\(status))") }
    }
}

// MARK: - Preferences

enum Prefs {
    static let d: UserDefaults = {
        let d = UserDefaults.standard
        // On until turned off. bool(forKey:) also reads launch arguments such as `-allowDirect NO`.
        d.register(defaults: ["haptics": true, "preferHEVC": true, "allowDirect": true])
        return d
    }()

    /// How this device appears in Glide on the PC.
    static var deviceName: String {
        get { d.string(forKey: "deviceName").flatMap { $0.isEmpty ? nil : $0 } ?? UIDevice.current.name }
        set { d.set(newValue, forKey: "deviceName") }
    }
    /// The relay chosen in Settings, or the one this build was made for.
    static var relay: String {
        get { d.string(forKey: "relay").flatMap { $0.isEmpty ? nil : $0 } ?? builtInRelay }
        set { d.set(newValue.isEmpty ? nil : newValue, forKey: "relay") }
    }
    static let builtInRelay = String(cString: glide_default_relay())
    static var inputMode: InputMode {
        get { InputMode(rawValue: d.string(forKey: "inputMode") ?? "") ?? .trackpad }
        set { d.set(newValue.rawValue, forKey: "inputMode") }
    }
    static var desktopSize: DesktopSize {
        get { DesktopSize(rawValue: d.string(forKey: "desktopSize") ?? "") ?? .fit }
        set { d.set(newValue.rawValue, forKey: "desktopSize") }
    }
    static var sound: SoundMode {
        get { SoundMode(rawValue: d.string(forKey: "sound") ?? "") ?? .onThisDevice }
        set { d.set(newValue.rawValue, forKey: "sound") }
    }
    static var clipboard: ClipboardMode {
        get { ClipboardMode(rawValue: d.string(forKey: "clipboard") ?? "") ?? .bidirectional }
        set { d.set(newValue.rawValue, forKey: "clipboard") }
    }
    static var haptics: Bool {
        get { d.bool(forKey: "haptics") }
        set { d.set(newValue, forKey: "haptics") }
    }
    static var preferHEVC: Bool {
        get { d.bool(forKey: "preferHEVC") }
        set { d.set(newValue, forKey: "preferHEVC") }
    }
    static var allowDirect: Bool {
        get { d.bool(forKey: "allowDirect") }
        set { d.set(newValue, forKey: "allowDirect") }
    }

    /// This device's long-term identity, created on first use.
    static var identity: String {
        if let id = Keychain.get("device-identity") { return id }
        let p = glide_generate_identity()!
        let id = String(cString: p)
        glide_string_free(p)
        Keychain.set("device-identity", id)
        return id
    }
}

// MARK: - Saved PCs

final class PCStore: ObservableObject {
    static let shared = PCStore()

    @Published private(set) var pcs: [PC] = []
    @Published private(set) var online: [String: Bool] = [:]
    /// The PC with a session open.
    @Published var active: UUID?

    private let file: URL
    private var pollTimer: Timer?
    /// Sample data (screenshots, UI tests) is never written.
    private var readOnly = false

    private init() {
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Glide", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        file = dir.appendingPathComponent("pcs.json")
        let dec = JSONDecoder()
        dec.dateDecodingStrategy = .iso8601
        if let data = try? Data(contentsOf: file) {
            if let list = try? dec.decode([PC].self, from: data) {
                pcs = list
            } else {
                // Never lose the list: keep the unreadable file aside.
                NSLog("Glide: could not read pcs.json; kept as pcs.unreadable.json")
                let aside = dir.appendingPathComponent("pcs.unreadable.json")
                try? FileManager.default.removeItem(at: aside)
                try? FileManager.default.copyItem(at: file, to: aside)
            }
        }
    }

    private func save() {
        guard !readOnly else { return }
        let enc = JSONEncoder()
        enc.outputFormatting = [.prettyPrinted, .sortedKeys]
        enc.dateEncodingStrategy = .iso8601
        if let data = try? enc.encode(pcs) {
            try? data.write(to: file, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        }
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
        if !readOnly {
            setPassword(id, nil)
            setUnlockSecret(id, nil)
        }
        save()
    }

    func duplicateHost(_ hostID: String, except: UUID?) -> PC? {
        pcs.first { $0.hostID == hostID && $0.id != except }
    }

    // The PC's Glide password, used when it asks to pair.
    func password(_ id: UUID) -> String? { Keychain.get("password-\(id.uuidString)") }
    func setPassword(_ id: UUID, _ password: String?) { Keychain.set("password-\(id.uuidString)", password) }

    // The PIN or password that signs in to Windows, typed on the PC's lock screen.
    func unlockSecret(_ id: UUID) -> String? { Keychain.get("unlock-\(id.uuidString)") }
    func setUnlockSecret(_ id: UUID, _ secret: String?) { Keychain.set("unlock-\(id.uuidString)", secret) }

    func useSampleData(_ list: [PC], online: [String: Bool]) {
        stopPolling()
        readOnly = true
        pcs = list
        self.online = online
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
        guard !readOnly else { return }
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
