import Foundation

/// A saved Windows PC.
struct PC: Codable, Identifiable, Hashable {
    var id = UUID()
    /// 9-digit Glide ID, digits only.
    var hostID: String
    /// Name chosen by the user; empty means "use the PC's own name".
    var friendlyName: String = ""
    /// Name reported by the PC on the last connection.
    var hostName: String = ""
    var favorite = false
    /// Host identity key pinned on first connection (base64).
    var pinnedKey: String?
    var lastConnected: Date?
    var startFullScreen = false
    /// Fit the PC's desktop to this Mac's window, as Windows App does.
    var resolution: ResolutionMode = .matchMac
    var clipboard: ClipboardMode = .bidirectional
    var sound: SoundMode = .onThisMac
    /// Reconnect on its own when the network drops (Windows App's General tab).
    var reconnect = true
    /// Left and right mouse buttons swapped on the PC.
    var swapMouseButtons = false
    /// Remote display shown last time.
    var display: UInt32?
    /// The PC may use this Mac's camera and microphone (Windows App's Redirect: Cameras, Microphone).
    var redirectCameras = true
    var redirectMicrophone = true
    /// One PC screen per Mac display, each in full screen.
    var useAllMonitors = false
    /// Mac folders shown on the PC as a drive.
    var redirectFolders = false
    var folders: [SharedFolder] = []
    /// Network adapters that can wake the PC, as it last reported them.
    var wake: [WakeAdapter] = []
    /// The system it reported on the last connection ("Windows 11 Pro 24H2", "macOS 15.2"…).
    var hostOS = ""
    /// Format of the saved settings; older files get the current defaults.
    var settingsVersion = PC.currentSettings

    static let currentSettings = 1

    var displayName: String {
        if !friendlyName.isEmpty { return friendlyName }
        if !hostName.isEmpty { return hostName }
        return PC.format(hostID)
    }

    var platform: HostPlatform { HostPlatform(os: hostOS) }

    /// Its symbol before there's a picture of its screen.
    var symbol: String { platform == .mac ? "desktopcomputer" : "pc" }

    static func digits(_ s: String) -> String { s.filter(\.isNumber) }

    static func format(_ id: String) -> String {
        let d = Array(digits(id))
        guard d.count == 9 else { return String(d) }
        return "\(String(d[0..<3])) \(String(d[3..<6])) \(String(d[6..<9]))"
    }

    static func isValid(_ id: String) -> Bool {
        let d = digits(id)
        return d.count == 9 && d.first != "0"
    }
}

extension PC {
    private enum CodingKeys: String, CodingKey {
        case id, hostID, friendlyName, hostName, favorite, pinnedKey, lastConnected, startFullScreen, resolution, clipboard, sound, reconnect, swapMouseButtons, display, settingsVersion
        case redirectCameras, redirectMicrophone, useAllMonitors, redirectFolders, folders, wake, hostOS
    }

    /// Missing or unknown values fall back to defaults, so a saved list
    /// always loads, whatever version wrote it.
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        hostID = try c.decode(String.self, forKey: .hostID)
        id = (try? c.decode(UUID.self, forKey: .id)) ?? UUID()
        friendlyName = (try? c.decode(String.self, forKey: .friendlyName)) ?? ""
        hostName = (try? c.decode(String.self, forKey: .hostName)) ?? ""
        favorite = (try? c.decode(Bool.self, forKey: .favorite)) ?? false
        pinnedKey = try? c.decode(String.self, forKey: .pinnedKey)
        lastConnected = try? c.decode(Date.self, forKey: .lastConnected)
        startFullScreen = (try? c.decode(Bool.self, forKey: .startFullScreen)) ?? false
        clipboard = (try? c.decode(ClipboardMode.self, forKey: .clipboard)) ?? .bidirectional
        sound = (try? c.decode(SoundMode.self, forKey: .sound)) ?? .onThisMac
        // Was one switch for every PC in Settings before.
        reconnect = (try? c.decode(Bool.self, forKey: .reconnect)) ?? Prefs.autoReconnect
        swapMouseButtons = (try? c.decode(Bool.self, forKey: .swapMouseButtons)) ?? false
        display = try? c.decode(UInt32.self, forKey: .display)
        redirectCameras = (try? c.decode(Bool.self, forKey: .redirectCameras)) ?? true
        redirectMicrophone = (try? c.decode(Bool.self, forKey: .redirectMicrophone)) ?? true
        useAllMonitors = (try? c.decode(Bool.self, forKey: .useAllMonitors)) ?? false
        redirectFolders = (try? c.decode(Bool.self, forKey: .redirectFolders)) ?? false
        folders = (try? c.decode([SharedFolder].self, forKey: .folders)) ?? []
        wake = (try? c.decode([WakeAdapter].self, forKey: .wake)) ?? []
        hostOS = (try? c.decode(String.self, forKey: .hostOS)) ?? ""
        let version = (try? c.decode(Int.self, forKey: .settingsVersion)) ?? 0
        // Before version 1 "keep" was only the default, never a choice.
        resolution = version >= 1 ? ((try? c.decode(ResolutionMode.self, forKey: .resolution)) ?? .matchMac) : .matchMac
        settingsVersion = PC.currentSettings
    }
}

/// A Mac folder the PC sees in its Glide drive.
struct SharedFolder: Codable, Hashable, Identifiable {
    var id = UUID()
    var name: String
    var path: String
    var readOnly = false

    init(name: String, path: String, readOnly: Bool = false) {
        self.name = name
        self.path = path
        self.readOnly = readOnly
    }

    private enum CodingKeys: String, CodingKey { case id, name, path, readOnly }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        path = try c.decode(String.self, forKey: .path)
        id = (try? c.decode(UUID.self, forKey: .id)) ?? UUID()
        name = (try? c.decode(String.self, forKey: .name)) ?? URL(fileURLWithPath: path).lastPathComponent
        readOnly = (try? c.decode(Bool.self, forKey: .readOnly)) ?? false
    }
}

/// A network adapter of the PC that can wake it with a magic packet.
struct WakeAdapter: Codable, Hashable {
    /// "AA:BB:CC:DD:EE:FF".
    var mac: String
    /// "192.168.1.20/24", when known.
    var ipv4: String?
    var wired: Bool
    var armed: Bool

    private enum CodingKeys: String, CodingKey { case mac, ipv4, wired, armed }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        mac = try c.decode(String.self, forKey: .mac)
        ipv4 = try? c.decode(String.self, forKey: .ipv4)
        wired = (try? c.decode(Bool.self, forKey: .wired)) ?? false
        armed = (try? c.decode(Bool.self, forKey: .armed)) ?? false
    }
}

enum ResolutionMode: String, Codable, CaseIterable, Identifiable {
    case matchMac, keep
    var id: String { rawValue }
    var title: String {
        switch self {
        case .keep: "Keep the PC's resolution"
        case .matchMac: "Fit to the window"
        }
    }
}

enum ClipboardMode: String, Codable, CaseIterable, Identifiable {
    case bidirectional, macToPC, pcToMac, off
    var id: String { rawValue }
    var title: String {
        switch self {
        case .bidirectional: "Bidirectional"
        case .macToPC: "Local to Remote Only"
        case .pcToMac: "Remote to Local Only"
        case .off: "Disabled"
        }
    }
    var wire: String {
        switch self {
        case .bidirectional: "Bidirectional"
        case .macToPC: "LocalToRemote"
        case .pcToMac: "RemoteToLocal"
        case .off: "Disabled"
        }
    }
    var sendsLocal: Bool { self == .bidirectional || self == .macToPC }
    var receivesRemote: Bool { self == .bidirectional || self == .pcToMac }
}

enum SoundMode: String, Codable, CaseIterable, Identifiable {
    case onThisMac, onPC

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = SoundMode(rawValue: raw) ?? .onPC
    }

    var id: String { rawValue }
    var title: String {
        switch self {
        case .onThisMac: "On this computer"
        case .onPC: "On the remote PC"
        }
    }
    var wire: String {
        switch self {
        case .onThisMac: "OnThisMac"
        case .onPC: "OnRemote"
        }
    }
}

// MARK: - Messages from the Rust core

struct DisplayInfo: Decodable, Hashable {
    let id: UInt32
    let name: String
    let x: Int32
    let y: Int32
    let width: UInt32
    let height: UInt32
    let refresh_hz: UInt32
    let scale_percent: UInt32
    let primary: Bool
    let modes: [[UInt32]]
}

struct HostInfo: Decodable {
    let name: String
    let user: String
    let os: String
    let version: String
    let displays: [DisplayInfo]
    let active_display: UInt32
    let desktop: String

    var isLocked: Bool { desktop == "Locked" || desktop == "Secure" }
    /// Glide can sign in for the user: on the lock screen, and from 1.4.0 on
    /// the sign-in screen after a restart.
    var needsSignIn: Bool {
        desktop == "Locked" || (desktop == "SignedOut" && version.compare("1.4.0", options: .numeric) != .orderedAscending)
    }
    var activeDisplay: DisplayInfo? { displays.first { $0.id == active_display } ?? displays.first }
}

struct HostStats: Decodable {
    let fps: Float
    let bitrate_kbps: UInt32
    let target_kbps: UInt32
    let encode_ms: Float
    let encoder: String
    let width: UInt32
    let height: UInt32
}

struct ClientStats: Decodable {
    let path: String
    let rtt_ms: Float
    let latency_ms: Float
    let fps: Float
    let kbps: UInt32
    let host: HostStats?
}

struct ConnectedEvent: Decodable {
    let host: HostInfo
    let host_key: String
    let paired_now: Bool
}

/// The PC's use of this Mac's microphone and camera.
struct DevicesEvent: Decodable, Equatable {
    struct Device: Decodable, Equatable {
        let state: String
        let reason: String?
        var inUse: Bool { state == "in_use" }
    }
    struct Format: Decodable, Equatable {
        let width: Int
        let height: Int
        let fps: Int
    }
    let mic: Device
    let camera: Device
    let camera_format: Format?
}

struct WakeInfoEvent: Decodable {
    let adapters: [WakeAdapter]
}

struct ClipboardEvent: Decodable {
    struct Item: Decodable {
        let kind: String
        let data: String
    }
    let items: [Item]
}

enum PathKind {
    case relay, direct, lan

    init(_ s: String) {
        switch s.lowercased() {
        case "lan", "directlan": self = .lan
        case "direct", "internet": self = .direct
        default: self = .relay
        }
    }

    var title: String {
        switch self {
        case .relay: "Relayed"
        case .direct: "Direct"
        case .lan: "Direct, local network"
        }
    }

    /// As Windows App's Connection Information names the transport.
    var transport: String {
        switch self {
        case .relay: "WebSocket (Relay)"
        case .direct: "UDP"
        case .lan: "UDP (Local Direct)"
        }
    }
}

/// Why a session ended, with the text shown to the user.
struct SessionError: Equatable {
    let code: String
    let message: String?

    var title: String {
        switch code {
        case "offline": "The PC is offline"
        case "timeout": "The PC didn't answer"
        case "busy": "The PC is busy"
        case "wrong_password", "too_many_attempts": "Too many wrong passwords"
        case "pairing_disabled": "The PC isn't accepting new Macs"
        case "host_key_mismatch": "This PC's identity changed"
        case "incompatible": "Glide versions don't match"
        case "relay_unreachable": "No internet connection"
        case "closed": "The session ended"
        case "ended_at_pc": "Someone at the PC ended the session"
        case "no_relay": "Choose a relay"
        case "invalid": "Something's wrong with this PC's settings"
        default: "The connection was lost"
        }
    }

    var detail: String {
        switch code {
        case "offline": "Make sure the PC is on, awake and connected to the internet, then try again."
        case "timeout": "The PC was found but didn't respond. Try again in a moment."
        case "busy": "Another session is starting on the PC. Try again in a moment."
        case "wrong_password", "too_many_attempts": "Wait a few minutes, then try again with the password set in Glide on the PC."
        case "pairing_disabled": "Turn on “Allow new Macs to pair” in Glide on the PC, then try again."
        case "host_key_mismatch": "If Glide was reinstalled on the PC, remove this PC and add it again."
        case "incompatible": "Update Glide on the PC and on this Mac."
        case "relay_unreachable": "Check this Mac's internet connection and try again."
        case "closed": message.flatMap { $0.isEmpty ? nil : $0 } ?? "The PC ended the session."
        case "ended_at_pc": "Ctrl was pressed three times on the PC's own keyboard."
        case "no_relay": "Enter your relay's address in Glide › Settings › Advanced."
        case "invalid": message ?? ""
        default: "Check the network on both computers and try again."
        }
    }

    /// Worth retrying automatically after a session was up.
    var isTransient: Bool { ["lost", "timeout", "relay_unreachable", "offline"].contains(code) }
}
