//! Glide core: protocol, end-to-end crypto, relay + direct (QUIC) transports and
//! the authentication / pairing handshake shared by every client (Mac, Windows,
//! Linux, iPhone) and every host (Windows, Mac, Linux).

pub mod audio;
pub mod auth;
pub mod crypto;
pub mod files;
pub mod keys;
pub mod p2p;
pub mod platform;
pub mod proto;
pub mod relay;
pub mod session;
pub mod stun;
pub mod update;
pub mod ws;

pub use platform::Platform;
pub use proto::*;

use std::sync::OnceLock;

/// Release version; `GLIDE_VERSION` at build time overrides it (update tests).
pub const VERSION: &str = match option_env!("GLIDE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// First release whose PC understands `OpenTunnel` (SSH through Glide).
pub const TUNNELS_SINCE: &str = "1.1.0";

/// First release whose PC understands `ConfigureStream` (HiDPI scale, dynamic
/// refresh rate, and full-range BT.709 video).
pub const CONFIGURE_SINCE: &str = "1.2.0";

/// First release whose Mac decodes and renders 10-bit HEVC Main10 (`P010`).
pub const TEN_BIT_SINCE: &str = "1.2.1";

/// First release on both ends with the Mac's microphone and camera on the PC
/// (`OfferDevices`, `Devices`, the `MIC` and `CAMERA` packet classes).
pub const DEVICES_SINCE: &str = "1.3.0";

/// First release whose PC offers the "files" tunnel: files dropped or pasted
/// from the Mac, files copied on the PC for the Mac, and a shared Mac folder.
pub const FILES_SINCE: &str = "1.3.0";

/// First release on both ends with extra virtual monitors, one for each of
/// the Mac's screens (`ConfigureExtraDisplays`, `InputOn`, `DISPLAY_VIDEO`).
pub const DISPLAYS_SINCE: &str = "1.3.0";

/// First release on both ends that exchanges what Wake on LAN needs (`WakeInfo`).
pub const WAKE_SINCE: &str = "1.3.0";

/// True when dotted version `v` is `min` or later ("1.10.0" > "1.9.2").
/// Anything after a '-' or '+' is ignored; a part that isn't a number counts as 0.
pub fn version_at_least(v: &str, min: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        let core = v.trim().trim_start_matches('v');
        let core = core.split(['-', '+']).next().unwrap_or("");
        core.split('.').map(|p| p.parse().unwrap_or(0)).collect()
    }
    let (a, b) = (parts(v), parts(min));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    true
}

/// Default rendezvous / relay endpoint, from `GLIDE_RELAY_URL` at build time
/// (`scripts/release.sh` sets it to your relay). Overridable at runtime.
pub const DEFAULT_RELAY: &str = match option_env!("GLIDE_RELAY_URL") {
    Some(u) => u,
    None => "https://relay.invalid",
};

/// Whether this build has a relay built in. Builds published on GitHub have
/// none: whoever installs them enters their own relay in the settings.
pub const BUILT_IN_RELAY: bool = option_env!("GLIDE_RELAY_URL").is_some();

/// Whether `url` names a relay, rather than the placeholder a build without
/// one starts with.
pub fn is_relay(url: &str) -> bool {
    let u = url.trim();
    (u.starts_with("https://") || u.starts_with("http://")) && !u.contains("relay.invalid")
}

/// The relay to use when the settings name none: `DEFAULT_RELAY`, except on
/// Linux, whose release binaries are built on GitHub's runners without the
/// relay's URL (it stays out of public artifacts): there the release packs a
/// `relay-url` file next to them.
pub fn default_relay() -> String {
    #[cfg(target_os = "linux")]
    if DEFAULT_RELAY == "https://relay.invalid" {
        let file = std::env::current_exe().ok().and_then(|exe| std::fs::read_to_string(exe.with_file_name("relay-url")).ok());
        if let Some(url) = file.as_deref().map(str::trim).filter(|u| u.starts_with("https://") || u.starts_with("http://")) {
            return url.trim_end_matches('/').to_string();
        }
    }
    DEFAULT_RELAY.to_string()
}

/// Monotonic microseconds on a clock shared by every process on the machine
/// (time since boot), so the service and its session agent agree.
#[cfg(windows)]
pub fn now_us() -> u64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { let _ = QueryPerformanceFrequency(&mut f); }
        f.max(1)
    });
    let mut c = 0i64;
    unsafe { let _ = QueryPerformanceCounter(&mut c); }
    ((c as i128) * 1_000_000 / freq as i128) as u64
}

/// Monotonic microseconds on a clock shared by every process on the machine.
#[cfg(not(windows))]
pub fn now_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

/// Install the ring crypto provider for rustls (idempotent).
pub fn install_crypto_provider() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(test)]
mod version_tests {
    use super::version_at_least;

    #[test]
    fn compares_versions() {
        assert!(version_at_least("1.1.0", "1.1.0"));
        assert!(version_at_least("1.10.0", "1.9.9"));
        assert!(version_at_least("2.0", "1.1.0"));
        assert!(!version_at_least("1.0.9", "1.1.0"));
        assert!(!version_at_least("", "1.1.0"));
        assert!(version_at_least("1.1.0-beta", "1.1.0"));
    }
}
