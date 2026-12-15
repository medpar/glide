import Foundation

/// Wakes a sleeping PC on this Mac's network with a magic packet, through
/// the adapters the PC reported while connected.
enum WakeOnLAN {
    /// Sends magic packets for every adapter the PC reported; false if it reported none.
    @discardableResult
    static func wake(_ pc: PC) -> Bool {
        guard !pc.wake.isEmpty else { return false }
        for adapter in pc.wake {
            guard let mac = parseMAC(adapter.mac) else { continue }
            var packet = [UInt8](repeating: 0xFF, count: 6)
            for _ in 0..<16 { packet += mac }
            var targets = ["255.255.255.255"]
            if let ip = adapter.ipv4, let b = broadcast(ip) { targets.insert(b, at: 0) }
            for t in targets {
                for port: UInt16 in [9, 7] { send(packet, to: t, port: port) }
            }
        }
        return true
    }

    static func parseMAC(_ s: String) -> [UInt8]? {
        let parts = s.split(whereSeparator: { $0 == ":" || $0 == "-" }).compactMap { UInt8($0, radix: 16) }
        return parts.count == 6 ? parts : nil
    }

    /// "192.168.1.20/24" → "192.168.1.255".
    static func broadcast(_ cidr: String) -> String? {
        let p = cidr.split(separator: "/")
        guard p.count == 2, let prefix = Int(p[1]), (8...30).contains(prefix) else { return nil }
        let octets = p[0].split(separator: ".").compactMap { UInt32($0) }
        guard octets.count == 4, octets.allSatisfy({ $0 < 256 }) else { return nil }
        let ip = octets[0] << 24 | octets[1] << 16 | octets[2] << 8 | octets[3]
        let mask: UInt32 = prefix == 0 ? 0 : ~UInt32(0) << (32 - UInt32(prefix))
        let b = ip | ~mask
        return "\(b >> 24).\(b >> 16 & 255).\(b >> 8 & 255).\(b & 255)"
    }

    private static func send(_ packet: [UInt8], to host: String, port: UInt16) {
        let fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP)
        guard fd >= 0 else { return }
        defer { close(fd) }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &on, socklen_t(MemoryLayout<Int32>.size))
        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        guard inet_pton(AF_INET, host, &addr.sin_addr) == 1 else { return }
        _ = packet.withUnsafeBytes { buf in
            withUnsafePointer(to: &addr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    sendto(fd, buf.baseAddress, buf.count, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                }
            }
        }
    }
}
