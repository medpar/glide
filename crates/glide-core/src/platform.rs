//! Which operating system a peer runs, from the `os` it reports
//! (`HostInfo.os` for the computer being reached, `Hello.os` for the one
//! connecting). No field on the wire says it, so every end follows the same
//! convention for that text:
//!
//! - Windows: "Windows 11 Pro 24H2" and the like;
//! - macOS: "macOS 15.2";
//! - iOS and iPadOS: "iOS 18.2", "iPadOS 18.2";
//! - Linux: the distribution's PRETTY_NAME ("Ubuntu 24.04.1 LTS");
//! - the synthetic test host: "Synthetic test host".

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Windows,
    Mac,
    Linux,
    Ios,
    /// The synthetic test host, or an `os` nobody recognises yet.
    Other,
}

impl Platform {
    pub fn of(os: &str) -> Platform {
        let os = os.trim();
        let starts = |p: &str| os.len() >= p.len() && os[..p.len()].eq_ignore_ascii_case(p);
        if os.is_empty() || starts("Synthetic") {
            Platform::Other
        } else if starts("Windows") {
            Platform::Windows
        } else if starts("macOS") || starts("Mac OS") || starts("OS X") {
            Platform::Mac
        } else if starts("iOS") || starts("iPadOS") {
            Platform::Ios
        } else {
            Platform::Linux
        }
    }

    /// Where shortcuts use Ctrl (Windows, Linux) rather than ⌘ (macOS).
    pub fn uses_ctrl_shortcuts(self) -> bool {
        !matches!(self, Platform::Mac | Platform::Ios)
    }
}

#[cfg(test)]
mod tests {
    use super::Platform;

    #[test]
    fn recognises_each_os() {
        assert_eq!(Platform::of("Windows 11 Pro 24H2"), Platform::Windows);
        assert_eq!(Platform::of("macOS 15.2"), Platform::Mac);
        assert_eq!(Platform::of("iOS 18.2"), Platform::Ios);
        assert_eq!(Platform::of("iPadOS 18.2"), Platform::Ios);
        assert_eq!(Platform::of("Ubuntu 24.04.1 LTS"), Platform::Linux);
        assert_eq!(Platform::of("Fedora Linux 41 (Workstation Edition)"), Platform::Linux);
        assert_eq!(Platform::of("Synthetic test host"), Platform::Other);
        assert_eq!(Platform::of(""), Platform::Other);
        assert!(Platform::Linux.uses_ctrl_shortcuts());
        assert!(!Platform::Mac.uses_ctrl_shortcuts());
    }
}
