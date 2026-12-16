//! Signed update manifests, as the PC's service has read them since 1.0
//! (`update/windows.json`), for every app that updates itself the same way.
//!
//! A manifest names a version, where to download it, its SHA-256 and an
//! Ed25519 signature over `glide-update|{channel}|{version}|{sha256}`. The
//! channel keeps one app's file from passing for another's: "windows" (the
//! PC's service), "windows-client", "linux-x86_64", "linux-aarch64".
//! `glide-release sign <channel> …` writes them on the release Mac.

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Ed25519 key that signs releases (the private half stays on the release
/// Mac); `GLIDE_UPDATE_KEY` at build time replaces it for update tests.
pub const UPDATE_PUBLIC_KEY: &str = match option_env!("GLIDE_UPDATE_KEY") {
    Some(k) => k,
    None => "EG5UJ0gY19qK5Z2sRxpJzarjjiUfu3x7UCQ3Ak-2Qb8",
};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Manifest {
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    pub sig: String,
}

/// The message a manifest's signature covers.
pub fn signed_message(channel: &str, version: &str, sha256: &str) -> String {
    format!("glide-update|{channel}|{version}|{sha256}")
}

/// Checks the manifest's signature against `public_key` (URL-safe base64).
pub fn verify(m: &Manifest, channel: &str, public_key: &str) -> Result<()> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let key: [u8; 32] = b64.decode(public_key)?.try_into().map_err(|_| anyhow!("bad update key"))?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(&key)?;
    let sig: [u8; 64] = b64.decode(&m.sig)?.try_into().map_err(|_| anyhow!("bad signature"))?;
    let msg = signed_message(channel, &m.version, &m.sha256);
    key.verify_strict(msg.as_bytes(), &ed25519_dalek::Signature::from_bytes(&sig)).context("update signature")?;
    Ok(())
}

/// Checks downloaded bytes against the manifest's SHA-256.
pub fn check_download(m: &Manifest, data: &[u8]) -> Result<()> {
    let sha = sha256_hex(data);
    if sha != m.sha256 {
        anyhow::bail!("update download corrupted");
    }
    Ok(())
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// True when dotted version `candidate` is newer than `current`.
pub fn newer(candidate: &str, current: &str) -> bool {
    crate::version_at_least(candidate, current) && !crate::version_at_least(current, candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn signed_manifests_verify_for_their_channel_only() {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let public = b64.encode(key.verifying_key().to_bytes());
        let data = b"new version";
        let sha = sha256_hex(data);
        let sig = b64.encode(key.sign(signed_message("linux-x86_64", "1.4.0", &sha).as_bytes()).to_bytes());
        let m = Manifest { version: "1.4.0".into(), url: "https://example.invalid/x".into(), sha256: sha, size: 11, sig };
        assert!(verify(&m, "linux-x86_64", &public).is_ok());
        assert!(verify(&m, "windows", &public).is_err());
        assert!(check_download(&m, data).is_ok());
        assert!(check_download(&m, b"tampered").is_err());
        assert!(newer("1.4.0", "1.3.3"));
        assert!(!newer("1.3.3", "1.3.3"));
        assert!(!newer("1.3.2", "1.3.3"));
    }
}
