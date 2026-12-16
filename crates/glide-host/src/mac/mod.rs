//! macOS host: the sharing helper inside Glide.app. launchd runs it as a
//! per-user agent (`--service`); it captures with ScreenCaptureKit, encodes
//! with VideoToolbox and injects input with Quartz events.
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
