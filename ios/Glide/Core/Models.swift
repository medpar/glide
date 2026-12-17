import Foundation

/// A saved computer: a Windows PC, a Mac or a Linux machine.
struct PC: Codable, Identifiable, Hashable {
    var id = UUID()
    /// 9-digit Glide ID, digits only.
    var hostID: String
    /// Name chosen by the user; empty means "use the PC's own name".
    var friendlyName: String = ""
    /// Name reported by the PC on the last connection.
    var hostName: String = ""
    /// Operating system reported on the last connection ("Windows 11 Pro", "macOS 15.2").
    var hostOS: String = ""
    /// Host identity key pinned on first connection (base64).
    var pinnedKey: String?
    var lastConnected: Date?
    /// Remote display shown last time.
    var display: UInt32?

    var displayName: String {
        if !friendlyName.isEmpty { return friendlyName }
        if !hostName.isEmpty { return hostName }
        return PC.format(hostID)
    }

    var platform: HostPlatform { HostPlatform(os: hostOS) }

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
    init(hostID: String, friendlyName: String = "") {
        self.hostID = hostID
        self.friendlyName = friendlyName
    }

    private enum CodingKeys: String, CodingKey {
        case id, hostID, friendlyName, hostName, hostOS, pinnedKey, lastConnected, display
    }

    /// Missing or unknown values fall back to defaults, so a saved list
    /// always loads, whatever version wrote it.
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        hostID = try c.decode(String.self, forKey: .hostID)
        id = (try? c.decode(UUID.self, forKey: .id)) ?? UUID()
        friendlyName = (try? c.decode(String.self, forKey: .friendlyName)) ?? ""
        hostName = (try? c.decode(String.self, forKey: .hostName)) ?? ""
        hostOS = (try? c.decode(String.self, forKey: .hostOS)) ?? ""
        pinnedKey = try? c.decode(String.self, forKey: .pinnedKey)
        lastConnected = try? c.decode(Date.self, forKey: .lastConnected)
        display = try? c.decode(UInt32.self, forKey: .display)
    }
}

/// The operating system of the computer being reached, from the `os` it
/// reports, by the convention of `glide_core::Platform::of`.
enum HostPlatform: Equatable {
    case windows, mac, linux, ios, other

    init(os: String) {
        let os = os.trimmingCharacters(in: .whitespaces)
        func starts(_ p: String) -> Bool { os.range(of: p, options: [.anchored, .caseInsensitive]) != nil }
        if os.isEmpty || starts("Synthetic") {
            self = .other
        } else if starts("Windows") {
            self = .windows
        } else if starts("macOS") || starts("Mac OS") || starts("OS X") {
            self = .mac
        } else if starts("iOS") || starts("iPadOS") {
            self = .ios
        } else {
            self = .linux
        }
    }

    /// Shortcuts use Ctrl (Windows, Linux) rather than ⌘ (macOS).
    var usesCtrlShortcuts: Bool { self != .mac && self != .ios }

    /// SF Symbol for the computer in the list.
    var symbol: String {
        switch self {
        case .windows, .other: "display"
        case .mac: "desktopcomputer"
        case .linux: "terminal"
        case .ios: "ipad"
        }
    }

    /// What the Windows key is called on this computer's keyboards.
    var metaKey: String {
        switch self {
        case .mac, .ios: "⌘"
        case .linux: "Super"
        case .windows, .other: "Win"
        }
    }
}

/// What the input modes call a touch on the PC's picture.
enum InputMode: String, CaseIterable, Identifiable {
    /// The finger moves a pointer, as on a laptop's trackpad.
    case trackpad
    /// The pointer goes where the finger touches.
    case touch

    var id: String { rawValue }
    var title: String {
        switch self {
        case .trackpad: "Trackpad"
        case .touch: "Touch"
        }
    }
    var symbol: String {
        switch self {
        case .trackpad: "rectangle.and.hand.point.up.left"
        case .touch: "hand.tap"
        }
    }
}

/// The desktop the PC is asked for.
enum DesktopSize: String, CaseIterable, Identifiable {
    /// This device's native pixels at a scale that keeps the PC's text readable.
    case fit
    /// The same pixels with more room: smaller text, for zooming in.
    case larger
    /// The PC keeps its own resolution, scaled to fit.
    case keep

    var id: String { rawValue }
    var title: String {
        switch self {
        case .fit: "Fit to \(Device.model)"
        case .larger: "Larger desktop"
        case .keep: "Keep the PC's resolution"
        }
    }
}

enum ClipboardMode: String, CaseIterable, Identifiable {
    case bidirectional, localToRemote, remoteToLocal, off
    var id: String { rawValue }
    var title: String {
        switch self {
        case .bidirectional: "Bidirectional"
        case .localToRemote: "Local to Remote Only"
        case .remoteToLocal: "Remote to Local Only"
        case .off: "Disabled"
        }
    }
    var wire: String {
        switch self {
        case .bidirectional: "Bidirectional"
        case .localToRemote: "LocalToRemote"
        case .remoteToLocal: "RemoteToLocal"
        case .off: "Disabled"
        }
    }
    var sendsLocal: Bool { self == .bidirectional || self == .localToRemote }
    var receivesRemote: Bool { self == .bidirectional || self == .remoteToLocal }
}

enum SoundMode: String, CaseIterable, Identifiable {
    case onThisDevice, onPC
    var id: String { rawValue }
    var title: String {
        switch self {
        case .onThisDevice: "On this \(Device.model)"
        case .onPC: "On the remote PC"
        }
    }
    var wire: String {
        switch self {
        case .onThisDevice: "OnThisMac"
        case .onPC: "OnRemote"
        }
    }
}

// MARK: - Messages from the Rust core

struct DisplayInfo: Decodable, Hashable {
    let id: UInt32
    let name: String
    let width: UInt32
    let height: UInt32
    let refresh_hz: UInt32
    let scale_percent: UInt32
    let primary: Bool
}

struct HostInfo: Decodable {
    let name: String
    let os: String
    let version: String
    let displays: [DisplayInfo]
    let active_display: UInt32
    let desktop: String

    var activeDisplay: DisplayInfo? { displays.first { $0.id == active_display } ?? displays.first }
    /// Glide can sign in for the user: on the lock screen, and from 1.4.0 on
    /// the sign-in screen after a restart.
    var needsSignIn: Bool {
        desktop == "Locked" || (desktop == "SignedOut" && version.compare("1.4.0", options: .numeric) != .orderedAscending)
    }
}

struct HostStats: Decodable {
    let fps: Float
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
        case "pairing_disabled": "The PC isn't accepting new devices"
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
        case "incompatible": "Update Glide on the PC and on this \(Device.model)."
        case "relay_unreachable": "Check this \(Device.model)'s internet connection and try again."
        case "closed": message.flatMap { $0.isEmpty ? nil : $0 } ?? "The PC ended the session."
        case "ended_at_pc": "Ctrl was pressed three times on the PC's own keyboard."
        case "no_relay": "Enter your relay's address in Settings."
        case "invalid": message ?? ""
        default: "Check the network on both devices and try again."
        }
    }

    /// Worth retrying automatically after a session was up.
    var isTransient: Bool { ["lost", "timeout", "relay_unreachable", "offline"].contains(code) }
}
