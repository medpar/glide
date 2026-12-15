//! Automatic updates: a signed manifest on the relay; the service swaps its
//! own executable while idle and restarts.

use crate::server::Host;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Ed25519 key that signs releases (the private half stays on the release Mac); `GLIDE_UPDATE_KEY` at build time
/// replaces it for update tests.
pub const UPDATE_PUBLIC_KEY: &str = match option_env!("GLIDE_UPDATE_KEY") {
    Some(k) => k,
    None => "EG5UJ0gY19qK5Z2sRxpJzarjjiUfu3x7UCQ3Ak-2Qb8",
};

#[derive(Deserialize)]
struct Manifest {
    version: String,
    url: String,
    sha256: String,
    sig: String,
}

static STATE: Mutex<String> = Mutex::new(String::new());
static SOON: AtomicBool = AtomicBool::new(false);

pub fn state() -> String {
    STATE.lock().unwrap().clone()
}

fn set_state(s: &str) {
    *STATE.lock().unwrap() = s.to_string();
}

pub fn check_soon() {
    SOON.store(true, Ordering::Relaxed);
}

pub fn spawn_checker(host: Arc<Host>) {
    std::thread::Builder::new()
        .name("update".into())
        .spawn(move || {
            cleanup();
            let mut next = Instant::now() + Duration::from_secs(90);
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let forced = SOON.swap(false, Ordering::Relaxed);
                if !forced && Instant::now() < next {
                    continue;
                }
                // Often enough that a release reaches the PC within minutes;
                // installing still waits until nobody is connected.
                next = Instant::now() + Duration::from_secs(15 * 60);
                if !forced && !host.store().snapshot().auto_update {
                    continue;
                }
                match check_and_apply(&host) {
                    Ok(false) => set_state("Up to date"),
                    Ok(true) => {}
                    Err(e) => {
                        warn!("update check failed: {e:#}");
                        set_state("Couldn't check for updates");
                    }
                }
            }
        })
        .ok();
}

fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = std::fs::remove_file(dir.join("glide.old.exe"));
            let _ = std::fs::remove_file(dir.join("glide.new.exe"));
        }
    }
}

pub fn newer(candidate: &str, current: &str) -> bool {
    match (semver::Version::parse(candidate), semver::Version::parse(current)) {
        (Ok(a), Ok(b)) => a > b,
        _ => false,
    }
}

fn verify(m: &Manifest) -> Result<()> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let key: [u8; 32] = b64.decode(UPDATE_PUBLIC_KEY)?.try_into().map_err(|_| anyhow::anyhow!("bad key"))?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(&key)?;
    let sig: [u8; 64] = b64.decode(&m.sig)?.try_into().map_err(|_| anyhow::anyhow!("bad signature"))?;
    let msg = format!("glide-update|windows|{}|{}", m.version, m.sha256);
    key.verify_strict(msg.as_bytes(), &ed25519_dalek::Signature::from_bytes(&sig)).context("update signature")?;
    Ok(())
}

fn check_and_apply(host: &Host) -> Result<bool> {
    let relay = host.store().snapshot().relay;
    let raw = glide_core::ws::http_get(&format!("{}/update/windows.json", relay.trim_end_matches('/')), 64 << 10)?;
    let m: Manifest = serde_json::from_slice(&raw).context("update manifest")?;
    if !newer(&m.version, glide_core::VERSION) {
        return Ok(false);
    }
    verify(&m)?;
    info!("update {} available", m.version);
    set_state(&format!("Downloading {}", m.version));
    let data = glide_core::ws::http_get(&m.url, 128 << 20)?;
    let sha: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
    if sha != m.sha256 {
        bail!("update download corrupted");
    }
    // Never cut an active session: wait until nobody is connected.
    set_state(&format!("Version {} ready, installs when idle", m.version));
    while {
        let st = host.status().borrow().clone();
        st.session.is_some() || st.tunnels > 0
    } {
        std::thread::sleep(Duration::from_secs(30));
    }
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("install dir")?;
    let new = dir.join("glide.new.exe");
    let old = dir.join("glide.old.exe");
    std::fs::write(&new, &data)?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).context("moving current version aside")?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(e).context("installing update");
    }
    info!("updated to {}, restarting", m.version);
    super::service::restart_for_update();
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::newer("1.0.1", "1.0.0"));
        assert!(!super::newer("1.0.0", "1.0.0"));
        assert!(!super::newer("garbage", "1.0.0"));
    }
}
