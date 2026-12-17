//! Updates: the relay's signed manifest for this architecture
//! (`update/linux-x86_64.json` or `linux-aarch64.json`), the release's
//! tarball, its SHA-256 checked, unpacked, and its `install.sh --update` run,
//! which replaces the installed files and restarts the service.
//!
//! The service checks 90 s after it starts and every 15 minutes, and installs
//! only while no session or SSH connection is open; `glide --self-update`
//! checks and installs at once.

use super::http;
use super::notify::Notify;
use anyhow::{Context, Result, bail};
use glide_core::update::{Manifest, UPDATE_PUBLIC_KEY, check_download, newer, verify};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub fn channel() -> String {
    format!("linux-{}", std::env::consts::ARCH)
}

fn manifest(relay: &str) -> Result<Manifest> {
    let url = format!("{}/update/{}.json", relay.trim_end_matches('/'), channel());
    let raw = http::get(&url, 64 << 10).context("fetching the update manifest")?;
    let m: Manifest = serde_json::from_slice(&raw).context("update manifest")?;
    verify(&m, &channel(), UPDATE_PUBLIC_KEY)?;
    Ok(m)
}

/// Downloads and unpacks a release; returns its install.sh.
fn download(relay: &str, m: &Manifest) -> Result<PathBuf> {
    let url = if m.url.starts_with("http://") || m.url.starts_with("https://") {
        m.url.clone()
    } else {
        format!("{}/{}", relay.trim_end_matches('/'), m.url.trim_start_matches('/'))
    };
    let data = http::get(&url, 128 << 20).context("downloading the update")?;
    check_download(m, &data)?;
    let dir = cache_dir().join(format!("update-{}", m.version));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let tarball = dir.join("glide.tar.gz");
    std::fs::write(&tarball, &data)?;
    let out = Command::new("tar").arg("-xzf").arg(&tarball).arg("-C").arg(&dir).output().context("tar")?;
    if !out.status.success() {
        bail!("unpacking the update: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let script = dir.join("glide").join("install.sh");
    if !script.is_file() {
        bail!("the update has no install.sh");
    }
    Ok(script)
}

fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".cache")).join("glide")
}

/// Runs a release's installer. Inside the service it runs in a unit of its
/// own, so restarting the service doesn't stop it halfway.
fn install(script: &Path, from_service: bool) -> Result<()> {
    if from_service {
        let unit = format!("glide-update-{}", std::process::id());
        let status = Command::new("systemd-run").args(["--user", "--collect", "--quiet", "--unit", &unit]).arg(script).arg("--update").status();
        if status.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        warn!("update: systemd-run failed; running the installer here");
    }
    let status = Command::new(script).arg("--update").status().context("running install.sh")?;
    if !status.success() {
        bail!("install.sh failed ({status})");
    }
    Ok(())
}

/// The relay this host uses: the service's setting, else the built-in one.
fn relay_from_config(config: &Path) -> String {
    std::fs::read(config)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["relay"].as_str().map(str::to_string))
        .filter(|r| !r.is_empty())
        .unwrap_or_else(glide_core::default_relay)
}

/// `glide --self-update`: checks and, when there is a newer version, installs it.
pub fn self_update(config: &Path) -> Result<()> {
    glide_core::install_crypto_provider();
    let relay = relay_from_config(config);
    let m = manifest(&relay)?;
    if !newer(&m.version, glide_core::VERSION) {
        println!("Glide {} is up to date.", glide_core::VERSION);
        return Ok(());
    }
    println!("Installing Glide {}…", m.version);
    let script = download(&relay, &m)?;
    let result = install(&script, false);
    let _ = std::fs::remove_dir_all(cache_dir().join(format!("update-{}", m.version)));
    result?;
    println!("Glide {} is installed.", m.version);
    Ok(())
}

/// The service's checker, and what it last found for the app.
pub struct Updater {
    state: Mutex<String>,
    soon: Notify,
}

impl Updater {
    pub fn state(&self) -> String {
        self.state.lock().unwrap().clone()
    }

    pub fn check_soon(&self) {
        self.soon.bump();
    }

    fn set(&self, s: &str) {
        *self.state.lock().unwrap() = s.to_string();
    }
}

/// Starts checking for updates in the service; its own control socket says
/// whether updates are on and whether anyone is connected.
pub fn spawn_checker(socket: PathBuf) -> std::sync::Arc<Updater> {
    let u = std::sync::Arc::new(Updater { state: Mutex::new(String::new()), soon: Notify::default() });
    let me = u.clone();
    let _ = std::thread::Builder::new().name("update".into()).spawn(move || {
        let mut next = Instant::now() + Duration::from_secs(90);
        let mut tidy = true;
        loop {
            let seen = me.soon.seen();
            me.soon.wait(seen, next.saturating_duration_since(Instant::now()));
            let forced = me.soon.seen() != seen;
            if !forced && Instant::now() < next {
                continue;
            }
            if std::mem::take(&mut tidy) {
                // What an earlier update unpacked (its installer has long finished).
                for e in std::fs::read_dir(cache_dir()).into_iter().flatten().flatten() {
                    if e.file_name().to_string_lossy().starts_with("update-") {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
            next = Instant::now() + Duration::from_secs(15 * 60);
            let Ok(status) = crate::control::request(&socket, &json!({"cmd": "status"})) else { continue };
            if !forced && status["auto_update"].as_bool() == Some(false) {
                continue;
            }
            let relay = status["relay"].as_str().map(str::to_string).filter(|r| !r.is_empty()).unwrap_or_else(glide_core::default_relay);
            match check_and_apply(&me, &relay, &socket) {
                Ok(false) => me.set("Up to date"),
                Ok(true) => {}
                Err(e) => {
                    warn!("update check failed: {e:#}");
                    me.set("Couldn't check for updates");
                }
            }
        }
    });
    u
}

fn busy(socket: &Path) -> bool {
    match crate::control::request(socket, &json!({"cmd": "status"})) {
        Ok(st) => !st["session"].is_null() || st["ssh"].as_u64().unwrap_or(0) > 0,
        Err(_) => true,
    }
}

fn check_and_apply(u: &Updater, relay: &str, socket: &Path) -> Result<bool> {
    let m = manifest(relay)?;
    if !newer(&m.version, glide_core::VERSION) {
        return Ok(false);
    }
    info!("update {} available", m.version);
    u.set(&format!("Downloading {}", m.version));
    let script = download(relay, &m)?;
    // Never cut an open session: wait until nobody is connected.
    u.set(&format!("Version {} ready, installs when idle", m.version));
    while busy(socket) {
        std::thread::sleep(Duration::from_secs(30));
    }
    info!("installing {}", m.version);
    u.set(&format!("Installing {}", m.version));
    install(&script, true)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn channel_names_the_architecture() {
        let c = super::channel();
        assert!(c == "linux-x86_64" || c == "linux-aarch64", "{c}");
    }
}
