//! macOS host: the sharing helper inside Glide.app. launchd runs it as a
//! per-user agent (`--service`); it captures with ScreenCaptureKit, encodes
//! with VideoToolbox and injects input with Quartz events.
//!
//! Until the engine lands, the host falls back to the synthetic one.

use crate::engine::Backend;
use std::path::PathBuf;
use std::sync::Arc;

const USAGE: &str = "usage: glide --service [--synthetic] | --status | --set-password (on stdin) | --set-relay URL | \
--allow-new-devices on|off | --disconnect | --check-update | --console [--synthetic] [--config PATH] [--relay URL] [--password PW]";

pub fn main(args: &[String]) -> anyhow::Result<()> {
    let paths = paths();
    if args.get(1).map(String::as_str) == Some("--service") {
        // --synthetic streams a test pattern, so the app can be tested without
        // the permissions the real capture needs.
        let backend = if args.iter().any(|a| a == "--synthetic") { Arc::new(crate::synthetic::SyntheticBackend) } else { backend()? };
        return crate::service::run(&paths, backend, Arc::new(crate::control::NoExtra));
    }
    match crate::control::cli(args, &paths.socket) {
        Some(result) => result,
        None => {
            eprintln!("{USAGE}");
            Ok(())
        }
    }
}

/// The service's files: settings and the control socket in Glide's own
/// folder, logs where Console.app looks for them.
fn paths() -> crate::service::Paths {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = home.join("Library/Application Support/Glide/Host");
    crate::service::Paths { config: dir.join("config.json"), socket: dir.join("control.sock"), logs: home.join("Library/Logs/Glide") }
}

pub fn backend() -> anyhow::Result<Arc<dyn Backend>> {
    Ok(Arc::new(crate::synthetic::SyntheticBackend))
}

/// The desktop's clipboard and file manager for file transfer, once this host
/// runs for real; None keeps the plain folders the synthetic host uses.
pub fn desk() -> Option<Arc<dyn crate::files::Desk>> {
    None
}

/// This machine's network adapters for Wake on LAN, once this host runs for
/// real; None keeps the synthetic host's made-up adapter.
pub fn wake_adapters() -> Option<Vec<glide_core::WakeAdapter>> {
    None
}
