import Foundation
import GlideCore

/// `ssh` to the saved PCs through Glide: the `--ssh-proxy` mode of this
/// executable, and the entries Glide keeps in ~/.ssh/config for it.
enum SSH {
    static let proxyFlag = "--ssh-proxy"

    static var proxyRequested: Bool { CommandLine.arguments.contains(proxyFlag) }

    /// ssh host names by PC ID, from the last sync.
    private(set) static var names: [String: String] = [:]

    /// What to type in Terminal for `pc`.
    static func command(for pc: PC) -> String {
        "ssh \(names[pc.hostID] ?? "glide-\(pc.hostID)")"
    }

    // MARK: ProxyCommand

    /// The PC ID in `host`, also in the dotted form ssh turns a bare 9-digit
    /// host into (615914444 → "36.182.27.204").
    static func hostID(_ host: String) -> String {
        let parts = host.split(separator: ".", omittingEmptySubsequences: false).compactMap { UInt32($0) }
        if parts.count == 4, parts.allSatisfy({ $0 < 256 }) {
            let n = parts.reduce(0) { $0 << 8 | $1 }
            if (100_000_000..<1_000_000_000).contains(n) { return String(n) }
        }
        return PC.digits(host)
    }

    /// `Glide --ssh-proxy <ID>`, ssh's ProxyCommand: the SSH connection on
    /// stdin and stdout, so nothing else may go to stdout. Messages go to
    /// stderr, which ssh shows. Test runs pass `--relay`, `--identity-file`
    /// and `--password` instead of using the saved PCs.
    static func runProxy() -> Int32 {
        func fail(_ message: String) -> Int32 {
            FileHandle.standardError.write(Data("glide: \(message)\n".utf8))
            return 1
        }
        let id = hostID(TestMode.arg(proxyFlag) ?? "")
        guard PC.isValid(id) else { return fail("Use the 9-digit ID of one of your PCs.") }
        let v = ProcessInfo.processInfo.operatingSystemVersion
        var config: [String: Any] = [
            "relay": TestMode.arg("--relay") ?? Prefs.relay,
            "host_id": id,
            "name": Prefs.deviceName,
            "os": "macOS \(v.majorVersion).\(v.minorVersion)",
            "direct": Prefs.allowDirect,
        ]
        if let file = TestMode.arg("--identity-file") {
            guard let identity = try? String(contentsOfFile: file, encoding: .utf8) else { return fail("Can't read \(file).") }
            config["identity"] = identity.trimmingCharacters(in: .whitespacesAndNewlines)
            if let password = TestMode.password { config["password"] = password }
        } else {
            guard let pc = PCStore.saved().first(where: { $0.hostID == id }), let identity = Secrets.get("device-identity") else {
                return fail("\(PC.format(id)) isn't one of your PCs. Add it in Glide and connect to it once.")
            }
            config["identity"] = identity
            if let key = pc.pinnedKey { config["pinned_host_key"] = key }
        }
        guard let data = try? JSONSerialization.data(withJSONObject: config), let json = String(data: data, encoding: .utf8) else {
            return fail("Can't start.")
        }
        return json.withCString { glide_ssh_proxy($0) }
    }

    // MARK: ~/.ssh/config

    /// Brings Glide's entries in ~/.ssh/config in line with `pcs`. Touches the
    /// files only when something changed.
    static func sync(_ pcs: [PC]) {
        guard let exe = Bundle.main.executablePath, !exe.contains("/AppTranslocation/") else { return }
        let dir = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".ssh", isDirectory: true)
        let file = dir.appendingPathComponent("config").resolvingSymlinksInPath()
        let exists = FileManager.default.fileExists(atPath: file.path)
        // Never rewrite a file that can't be read as it is.
        guard let text = exists ? try? String(contentsOf: file, encoding: .utf8) : "" else { return }
        let named = pcs.map { (id: $0.hostID, name: $0.friendlyName.isEmpty ? $0.hostName : $0.friendlyName) }
        let entries = SSHConfigFile.entries(named, taken: SSHConfigFile.userHostNames(text))
        names = Dictionary(entries.map { ($0.hostID, $0.name) }, uniquingKeysWith: { a, _ in a })
        let updated = SSHConfigFile.updated(text, entries: entries, proxy: exe)
        if updated != text {
            if !exists {
                try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            }
            write(updated, to: file, mode: 0o600)
        }
        let known = dir.appendingPathComponent("glide_known_hosts")
        if let keys = try? String(contentsOf: known, encoding: .utf8) {
            let pruned = SSHConfigFile.prunedKnownHosts(keys, keep: Set(pcs.map(\.hostID)))
            if pruned != keys { write(pruned, to: known, mode: 0o600) }
        }
    }

    /// Writes atomically, keeping the file's permissions (`mode` for a new one).
    private static func write(_ text: String, to url: URL, mode: Int) {
        let old = (try? FileManager.default.attributesOfItem(atPath: url.path))?[.posixPermissions] as? Int
        do {
            try text.write(to: url, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: old ?? mode], ofItemAtPath: url.path)
        } catch {
            NSLog("Glide: could not update \(url.path): \(error.localizedDescription)")
        }
    }
}
