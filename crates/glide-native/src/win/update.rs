//! Glide Connect's own updates: a manifest signed for the "windows-client"
//! channel at `{relay}/update/windows-client.json`, naming a new
//! GlideConnectSetup.exe. The app installs it when no session is open.

use anyhow::{Context, Result};
use glide_core::update::{self, Manifest};

pub const CHANNEL: &str = "windows-client";
/// The setup is about 40 MB; anything far bigger isn't ours.
const MAX_SETUP: u64 = 256 << 20;

/// The manifest, as JSON, when the relay offers a newer version.
pub fn check(relay: &str) -> Result<Option<String>> {
    let url = format!("{}/update/{CHANNEL}.json", relay.trim_end_matches('/'));
    let raw = glide_core::ws::http_get(&url, 64 << 10)?;
    let m: Manifest = serde_json::from_slice(&raw).context("update manifest")?;
    if !update::newer(&m.version, glide_core::VERSION) {
        return Ok(None);
    }
    update::verify(&m, CHANNEL, update::UPDATE_PUBLIC_KEY)?;
    Ok(Some(serde_json::to_string(&m)?))
}

/// Downloads the setup `manifest` names to `path`, once it checks out.
pub fn download(manifest: &str, path: &str) -> Result<()> {
    let m: Manifest = serde_json::from_str(manifest).context("update manifest")?;
    update::verify(&m, CHANNEL, update::UPDATE_PUBLIC_KEY)?;
    anyhow::ensure!(m.size <= MAX_SETUP, "update too large");
    let max = if m.size > 0 { m.size } else { MAX_SETUP };
    let data = glide_core::ws::http_get(&m.url, max as usize)?;
    update::check_download(&m, &data)?;
    let path = std::path::Path::new(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = path.with_extension("part");
    std::fs::write(&partial, &data)?;
    std::fs::rename(&partial, path).context("saving the update")?;
    Ok(())
}
