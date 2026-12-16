//! Linux host: a systemd user service in the user's GNOME session. It
//! captures and injects input through GNOME's remote desktop interfaces
//! (Mutter's ScreenCast and RemoteDesktop over D-Bus, frames over PipeWire).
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

/// The service's files, where the XDG base directories put them: settings in
/// ~/.config/glide, the control socket in the session's runtime folder, logs
/// in ~/.local/state/glide.
fn paths() -> crate::service::Paths {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let xdg = |var: &str, fallback: &str| std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(fallback));
    let config = xdg("XDG_CONFIG_HOME", ".config").join("glide");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).map(|p| p.join("glide")).unwrap_or_else(|| config.clone());
    crate::service::Paths { config: config.join("host.json"), socket: runtime.join("control.sock"), logs: xdg("XDG_STATE_HOME", ".local/state").join("glide") }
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
