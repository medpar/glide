import Foundation
import ServiceManagement

/// Glide Host, the helper inside Glide.app (Contents/Library/LoginItems) that
/// shares this Mac: launchd runs it in the background as a per-user agent
/// once Settings › Sharing registers it, and Glide talks to it over its
/// control socket (crates/glide-host/src/control.rs).
enum GlideHost {
    static let agent = SMAppService.agent(plistName: "io.github.medpar.glide.host.plist")

    /// Where the host puts it (crates/glide-host/src/mac/mod.rs): under $HOME.
    static var socketPath: String {
        let home = ProcessInfo.processInfo.environment["HOME"] ?? NSHomeDirectory()
        return home + "/Library/Application Support/Glide/Host/control.sock"
    }

    struct Failure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
        static let notRunning = Failure(message: "Glide Host isn't running.")
    }

    /// Sends one request and returns the answer: one JSON line each way, one
    /// connection each. Blocks for up to a few seconds; not on the main thread.
    static func request(_ req: [String: Any]) throws -> [String: Any] {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw Failure.notRunning }
        defer { close(fd) }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        var timeout = timeval(tv_sec: 5, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        let path = Array(socketPath.utf8)
        guard path.count < MemoryLayout.size(ofValue: addr.sun_path) else { throw Failure.notRunning }
        addr.sun_family = sa_family_t(AF_UNIX)
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        withUnsafeMutableBytes(of: &addr.sun_path) { $0.copyBytes(from: path) }
        let connected = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
        }
        guard connected == 0 else { throw Failure.notRunning }

        var line = try JSONSerialization.data(withJSONObject: req)
        line.append(0x0A)
        let written = line.withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
        guard written == line.count else { throw Failure.notRunning }

        var answer = Data()
        var chunk = [UInt8](repeating: 0, count: 16 << 10)
        while !answer.contains(0x0A), answer.count < 4 << 20 {
            let n = read(fd, &chunk, chunk.count)
            guard n > 0 else { break }
            answer.append(contentsOf: chunk[0..<n])
        }
        guard let reply = try? JSONSerialization.jsonObject(with: answer) as? [String: Any] else { throw Failure.notRunning }
        // A refused request answers with only an error; the status has the ID.
        if reply["id"] == nil, let message = reply["error"] as? String { throw Failure(message: message) }
        return reply
    }

    /// `Glide --sharing on|off|status`: turns sharing on or off as Settings
    /// does and prints where launchd stands (test runs).
    static func command(_ arg: String) -> Int32 {
        do {
            switch arg {
            case "on": try agent.register()
            case "off": try agent.unregister()
            default: break
            }
        } catch {
            print("sharing: \(error.localizedDescription)")
            return 1
        }
        print("sharing: \(agent.status.name)")
        return 0
    }
}

extension SMAppService.Status {
    var name: String {
        switch self {
        case .notRegistered: "not registered"
        case .enabled: "enabled"
        case .requiresApproval: "requires approval"
        case .notFound: "not found"
        @unknown default: "unknown (\(rawValue))"
        }
    }
}

/// The helper's answer to `status`, as control.rs writes it, with what the
/// Mac adds (`permissions`) and what any host may add (`problem`).
struct SharingStatus: Decodable, Equatable {
    struct Session: Decodable, Equatable {
        let name: String
    }

    struct Device: Decodable, Equatable, Identifiable {
        let key: String
        let name: String
        /// Seconds since 1970; 0 before its first session.
        let last_seen: UInt64?
        var id: String { key }
    }

    struct Permissions: Decodable, Equatable {
        let screen_recording: Bool
        let accessibility: Bool
    }

    let id: String
    let online: Bool
    let session: Session?
    let has_password: Bool
    let allow_new_devices: Bool
    let devices: [Device]
    let permissions: Permissions?
    /// Why the host can't share the screen, in a sentence for people.
    let problem: String?
    /// The relay the host listens on, and whether its build has one built in.
    var relay: String?
    var built_in_relay: Bool?

    /// A build without a relay that has none set yet.
    var needsRelay: Bool { built_in_relay == false && !(relay ?? "").hasPrefix("http") || (relay ?? "").contains("relay.invalid") }

    init(id: String, online: Bool, session: Session? = nil, has_password: Bool, allow_new_devices: Bool, devices: [Device],
         permissions: Permissions? = nil, problem: String? = nil) {
        self.id = id
        self.online = online
        self.session = session
        self.has_password = has_password
        self.allow_new_devices = allow_new_devices
        self.devices = devices
        self.permissions = permissions
        self.problem = problem
    }

    init(_ json: [String: Any]) throws {
        let data = try JSONSerialization.data(withJSONObject: json)
        self = try JSONDecoder().decode(SharingStatus.self, from: data)
    }
}
