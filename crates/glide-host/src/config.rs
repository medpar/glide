//! Persistent host state: identity, ID, pairing password and trusted devices.

use anyhow::{Context, Result};
use glide_core::auth::Admission;
use glide_core::crypto::{Identity, b64, unb64};
use glide_core::relay::{new_host_id, unix_now};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Trusted {
    pub key: String,
    pub name: String,
    pub added: u64,
    #[serde(default)]
    pub last_seen: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct HostConfig {
    pub host_id: String,
    /// Protected (DPAPI on Windows) 64-byte identity.
    pub identity: String,
    /// Protected pairing password; empty when none is set.
    pub password: String,
    pub trusted: Vec<Trusted>,
    pub relay: String,
    /// Whether new devices may pair with the password.
    pub allow_new_devices: bool,
    pub auto_update: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        HostConfig {
            host_id: String::new(),
            identity: String::new(),
            password: String::new(),
            trusted: Vec::new(),
            relay: glide_core::DEFAULT_RELAY.to_string(),
            allow_new_devices: true,
            auto_update: true,
        }
    }
}

pub struct ConfigStore {
    path: PathBuf,
    cfg: Mutex<HostConfig>,
    identity: Identity,
    failures: Mutex<VecDeque<Instant>>,
}

impl ConfigStore {
    pub fn open(path: &Path) -> Result<Arc<ConfigStore>> {
        let mut cfg: HostConfig = match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).context("config is corrupt")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HostConfig::default(),
            Err(e) => return Err(e).context("reading config"),
        };
        let mut dirty = false;
        if cfg.host_id.is_empty() {
            cfg.host_id = new_host_id();
            dirty = true;
        }
        let identity = match secret::unprotect(&cfg.identity).ok().and_then(|b| Identity::from_bytes(&b).ok()) {
            Some(id) => id,
            None => {
                let id = Identity::generate();
                cfg.identity = secret::protect(&id.to_bytes())?;
                dirty = true;
                id
            }
        };
        if cfg.relay.is_empty() {
            cfg.relay = glide_core::DEFAULT_RELAY.to_string();
            dirty = true;
        }
        let store = Arc::new(ConfigStore { path: path.to_path_buf(), cfg: Mutex::new(cfg), identity, failures: Mutex::new(VecDeque::new()) });
        if dirty {
            store.save()?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot(&self) -> HostConfig {
        self.cfg.lock().unwrap().clone()
    }

    pub fn identity(&self) -> Identity {
        Identity::from_bytes(&self.identity.to_bytes()).expect("identity round-trips")
    }

    pub fn update(&self, f: impl FnOnce(&mut HostConfig)) -> Result<()> {
        f(&mut self.cfg.lock().unwrap());
        self.save()
    }

    fn save(&self) -> Result<()> {
        let json = serde_json::to_vec_pretty(&*self.cfg.lock().unwrap())?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, json).context("writing config")?;
        std::fs::rename(&tmp, &self.path).context("replacing config")?;
        Ok(())
    }

    pub fn password(&self) -> Option<String> {
        let p = self.cfg.lock().unwrap().password.clone();
        if p.is_empty() {
            return None;
        }
        secret::unprotect(&p).ok().and_then(|b| String::from_utf8(b).ok()).filter(|s| !s.is_empty())
    }

    pub fn set_password(&self, password: &str) -> Result<()> {
        let protected = if password.is_empty() { String::new() } else { secret::protect(password.trim().as_bytes())? };
        self.update(|c| c.password = protected)
    }

    pub fn forget_device(&self, key: &str) -> Result<()> {
        self.update(|c| c.trusted.retain(|t| t.key != key))
    }
}

impl Admission for ConfigStore {
    fn known(&self, client_key: &[u8; 32]) -> Option<String> {
        let key = b64(client_key);
        let mut cfg = self.cfg.lock().unwrap();
        let t = cfg.trusted.iter_mut().find(|t| t.key == key)?;
        t.last_seen = unix_now();
        let name = t.name.clone();
        drop(cfg);
        let _ = self.save();
        Some(name)
    }

    fn pairing_password(&self) -> Option<String> {
        if !self.cfg.lock().unwrap().allow_new_devices {
            return None;
        }
        self.password()
    }

    fn may_attempt(&self) -> bool {
        let mut f = self.failures.lock().unwrap();
        while f.front().is_some_and(|t| t.elapsed() > Duration::from_secs(600)) {
            f.pop_front();
        }
        f.len() < 10
    }

    fn record_failure(&self) {
        self.failures.lock().unwrap().push_back(Instant::now());
    }

    fn remember(&self, client_key: [u8; 32], name: &str) {
        let key = b64(&client_key);
        let now = unix_now();
        let _ = self.update(|c| {
            c.trusted.retain(|t| t.key != key);
            c.trusted.push(Trusted { key, name: name.chars().take(64).collect(), added: now, last_seen: now });
        });
    }
}

/// At-rest protection for secrets. DPAPI (machine scope) on Windows; the
/// config file itself is ACL'd to SYSTEM and Administrators by the installer.
pub mod secret {
    use super::*;

    #[cfg(windows)]
    pub fn protect(data: &[u8]) -> Result<String> {
        Ok(format!("dpapi:{}", b64(&crate::win::dpapi::protect(data)?)))
    }

    #[cfg(windows)]
    pub fn unprotect(s: &str) -> Result<Vec<u8>> {
        match s.strip_prefix("dpapi:") {
            Some(rest) => crate::win::dpapi::unprotect(&unb64(rest)?),
            None => unb64(s),
        }
    }

    #[cfg(not(windows))]
    pub fn protect(data: &[u8]) -> Result<String> {
        Ok(b64(data))
    }

    #[cfg(not(windows))]
    pub fn unprotect(s: &str) -> Result<Vec<u8>> {
        unb64(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_reload() {
        let dir = std::env::temp_dir().join(format!("glide-cfg-{}", rand::random::<u32>()));
        let path = dir.join("config.json");
        let a = ConfigStore::open(&path).unwrap();
        a.set_password("  hunter2 ").unwrap();
        a.remember([7u8; 32], "MacBook");
        let b = ConfigStore::open(&path).unwrap();
        assert_eq!(a.snapshot().host_id, b.snapshot().host_id);
        assert_eq!(a.identity().to_bytes(), b.identity().to_bytes());
        assert_eq!(b.password().as_deref(), Some("hunter2"));
        assert_eq!(b.known(&[7u8; 32]).as_deref(), Some("MacBook"));
        assert!(b.known(&[8u8; 32]).is_none());
        std::fs::remove_dir_all(dir).ok();
    }
}
