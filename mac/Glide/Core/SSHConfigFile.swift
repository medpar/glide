import Foundation

/// The part of ~/.ssh/config that Glide keeps: a Host entry per PC whose
/// ProxyCommand is Glide itself. It sits at the top of the file, so its
/// settings win over the user's own `Host *` defaults, and ends with `Host *`
/// so options at the top of the user's part still apply to every host.
/// Pure text in, text out.
enum SSHConfigFile {
    static let begin = "# Glide: begin. Glide keeps this part up to date with your PCs."
    static let end = "# Glide: end"
    static let knownHosts = "~/.ssh/glide_known_hosts"

    struct Entry: Equatable {
        var hostID: String
        /// Host names for `ssh`, besides glide-<ID>.
        var names: [String]
        var alias: String { "glide-\(hostID)" }
        /// What to type: `ssh <name>`.
        var name: String { names.first ?? alias }
    }

    /// One entry per PC ID, named after its PCs, skipping names that the
    /// user's own entries (`taken`) or another PC already use.
    static func entries(_ pcs: [(id: String, name: String)], taken: Set<String>) -> [Entry] {
        var used = taken
        var order: [String] = []
        var names: [String: [String]] = [:]
        for pc in pcs {
            if names[pc.id] == nil {
                names[pc.id] = []
                order.append(pc.id)
            }
            let s = slug(pc.name)
            guard !s.isEmpty, !s.hasPrefix("glide-"), !used.contains(s) else { continue }
            used.insert(s)
            names[pc.id]?.append(s)
        }
        return order.map { Entry(hostID: $0, names: names[$0] ?? []) }
    }

    /// "Alex's Work PC" → "alexs-work-pc".
    static func slug(_ name: String) -> String {
        let folded = name.folding(options: [.diacriticInsensitive, .widthInsensitive], locale: nil).lowercased()
        var out = ""
        for c in folded.unicodeScalars {
            if c == "'" || c == "\u{2019}" { continue }
            if ("a"..."z").contains(c) || ("0"..."9").contains(c) {
                out.unicodeScalars.append(c)
            } else if !out.isEmpty && !out.hasSuffix("-") {
                out.append("-")
            }
        }
        while out.hasSuffix("-") { out.removeLast() }
        return out
    }

    /// `text` with Glide's part set to `entries`, or taken out when there are none.
    static func updated(_ text: String, entries: [Entry], proxy: String) -> String {
        var l = lines(text)
        let part = entries.isEmpty ? [] : render(entries, proxy: proxy)
        if let r = region(l) {
            if part.isEmpty {
                // The blank line written after the part goes with it.
                let upper = r.upperBound + 1 < l.count && l[r.upperBound + 1].isEmpty ? r.upperBound + 1 : r.upperBound
                l.removeSubrange(r.lowerBound...upper)
            } else {
                l.replaceSubrange(r, with: part)
            }
        } else if !part.isEmpty {
            l = text.isEmpty ? part + [""] : part + [""] + l
        }
        return l.joined(separator: "\n")
    }

    /// Host names in the user's own entries, lowercased, without patterns.
    static func userHostNames(_ text: String) -> Set<String> {
        var names = Set<String>()
        var l = lines(text)
        if let r = region(l) { l.removeSubrange(r) }
        for line in l {
            let words = line.split(whereSeparator: { $0 == " " || $0 == "\t" || $0 == "=" })
            guard words.count > 1, words[0].lowercased() == "host" else { continue }
            for w in words.dropFirst() where !w.contains("*") && !w.contains("?") && !w.hasPrefix("!") {
                names.insert(w.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "\"")))
            }
        }
        return names
    }

    /// glide_known_hosts without the keys of PCs that are no longer saved, so
    /// a PC added again after reinstalling Glide on it isn't refused.
    static func prunedKnownHosts(_ text: String, keep ids: Set<String>) -> String {
        lines(text).filter { line in
            guard line.hasPrefix("glide-") else { return true }
            let host = line.prefix { $0 != " " && $0 != "," }.dropFirst("glide-".count)
            return ids.contains(String(host))
        }.joined(separator: "\n")
    }

    static func render(_ entries: [Entry], proxy: String) -> [String] {
        // ssh expands %-tokens in ProxyCommand.
        let exe = proxy.replacingOccurrences(of: "%", with: "%%")
        var out = [begin]
        for e in entries {
            out += [
                "Host " + (e.names + [e.alias]).joined(separator: " "),
                "  ProxyCommand \"\(exe)\" --ssh-proxy \(e.hostID)",
                "  HostKeyAlias \(e.alias)",
                "  UserKnownHostsFile \(knownHosts)",
                "  StrictHostKeyChecking accept-new",
                "  HashKnownHosts no",
                "  ServerAliveInterval 30",
            ]
        }
        out += ["Host *", end]
        return out
    }

    private static func lines(_ text: String) -> [String] {
        text.components(separatedBy: "\n")
    }

    /// Glide's part, markers included.
    private static func region(_ l: [String]) -> ClosedRange<Int>? {
        guard let b = l.firstIndex(where: { $0.hasPrefix("# Glide: begin") }),
              let e = l[b...].firstIndex(where: { $0.hasPrefix(end) }) else { return nil }
        return b...e
    }
}
