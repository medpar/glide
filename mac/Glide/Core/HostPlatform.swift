import Foundation

/// The system a remote computer runs, read from the `os` it reports
/// (`HostInfo.os`) the way `glide_core::Platform::of` reads it
/// (crates/glide-core/src/platform.rs): "Windows 11 Pro 24H2", "macOS 15.2",
/// a Linux distribution's name. A host that doesn't say, like the synthetic
/// test host, is `.other` and gets everything a Windows PC gets.
enum HostPlatform: Equatable {
    case windows, mac, linux, other

    init(os: String) {
        let os = os.trimmingCharacters(in: .whitespacesAndNewlines)
        func starts(_ prefix: String) -> Bool { os.range(of: prefix, options: [.anchored, .caseInsensitive]) != nil }
        if os.isEmpty || starts("Synthetic") {
            self = .other
        } else if starts("Windows") {
            self = .windows
        } else if starts("macOS") || starts("Mac OS") || starts("OS X") {
            self = .mac
        } else if starts("iOS") || starts("iPadOS") {
            // Never a host; nothing to change for it.
            self = .other
        } else {
            self = .linux
        }
    }

    /// Ctrl+Alt+Del, the Windows sign-in and the like, which only Windows has.
    var hasWindowsFeatures: Bool { self != .mac && self != .linux }
}
