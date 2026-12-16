//! Linux host: a systemd user service in the user's GNOME session. It
//! captures and injects input through GNOME's remote desktop interfaces
//! (Mutter's ScreenCast and RemoteDesktop over D-Bus, frames over PipeWire).
//!
//! Until the engine lands, the console host falls back to the synthetic one.

use crate::engine::Backend;
use std::sync::Arc;

pub fn main(_args: &[String]) -> anyhow::Result<()> {
    eprintln!("usage: glide --console [--synthetic] [--config PATH] [--relay URL] [--password PW]");
    Ok(())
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
