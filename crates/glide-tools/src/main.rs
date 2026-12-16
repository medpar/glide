//! glide-release keygen <key-file>
//! glide-release sign-windows <key-file> <exe> <version> <url>   (prints windows.json)
//! glide-release sign <channel> <key-file> <file> <version> <url>   (prints <channel>.json: windows-client, linux-x86_64, linux-aarch64)
//! glide-release pubkey <key-file>
//! glide-release sign-mac <key-file> <zip> <version> <build> <url> <min-macos>   (prints appcast.xml)
//! glide-release report-keygen <key-file>   (prints the public key PCs seal health reports to)
//! glide-release open-report <key-file> [<sealed-file>]   (reads stdin without a file; prints the report)

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

fn load(path: &str) -> Result<SigningKey> {
    let s = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let b = URL_SAFE_NO_PAD.decode(s.trim())?;
    Ok(SigningKey::from_bytes(&b.try_into().map_err(|_| anyhow::anyhow!("bad key"))?))
}

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("keygen") => {
            let path = a.get(2).context("key file")?;
            if std::path::Path::new(path).exists() {
                bail!("{path} exists");
            }
            let k = SigningKey::generate(&mut rand::rngs::OsRng);
            std::fs::write(path, URL_SAFE_NO_PAD.encode(k.to_bytes()))?;
            println!("{}", URL_SAFE_NO_PAD.encode(k.verifying_key().to_bytes()));
        }
        Some("pubkey") => {
            let k = load(a.get(2).context("key file")?)?;
            println!("{}", URL_SAFE_NO_PAD.encode(k.verifying_key().to_bytes()));
        }
        Some("sign-windows") => {
            let k = load(a.get(2).context("key file")?)?;
            let exe = std::fs::read(a.get(3).context("exe")?)?;
            let version = a.get(4).context("version")?;
            let url = a.get(5).context("url")?;
            let sha = hex(&Sha256::digest(&exe));
            let msg = format!("glide-update|windows|{version}|{sha}");
            let sig = URL_SAFE_NO_PAD.encode(k.sign(msg.as_bytes()).to_bytes());
            let m = serde_json::json!({ "version": version, "url": url, "sha256": sha, "size": exe.len(), "sig": sig });
            println!("{}", serde_json::to_string_pretty(&m)?);
        }
        Some("sign") => {
            // Any other app that updates itself from a signed manifest (glide_core::update).
            let channel = a.get(2).context("channel")?;
            let k = load(a.get(3).context("key file")?)?;
            let file = std::fs::read(a.get(4).context("file")?)?;
            let version = a.get(5).context("version")?;
            let url = a.get(6).context("url")?;
            let sha = glide_core::update::sha256_hex(&file);
            let sig = URL_SAFE_NO_PAD.encode(k.sign(glide_core::update::signed_message(channel, version, &sha).as_bytes()).to_bytes());
            let m = glide_core::update::Manifest { version: version.clone(), url: url.clone(), sha256: sha, size: file.len() as u64, sig };
            glide_core::update::verify(&m, channel, &URL_SAFE_NO_PAD.encode(k.verifying_key().to_bytes()))?;
            println!("{}", serde_json::to_string_pretty(&m)?);
        }
        Some("sign-mac") => {
            // Sparkle appcast: EdDSA (ed25519) signature over the archive bytes.
            let k = load(a.get(2).context("key file")?)?;
            let zip = std::fs::read(a.get(3).context("zip")?)?;
            let version = xml(a.get(4).context("version")?);
            let build = xml(a.get(5).context("build")?);
            let url = xml(a.get(6).context("url")?);
            let min_os = xml(a.get(7).map(String::as_str).unwrap_or("14.0"));
            let sig = k.sign(&zip);
            k.verifying_key().verify_strict(&zip, &sig)?;
            let sig = STANDARD.encode(sig.to_bytes());
            println!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
  <channel>
    <title>Glide</title>
    <item>
      <title>Glide {version}</title>
      <sparkle:version>{build}</sparkle:version>
      <sparkle:shortVersionString>{version}</sparkle:shortVersionString>
      <sparkle:minimumSystemVersion>{min_os}</sparkle:minimumSystemVersion>
      <enclosure url="{url}" length="{len}" type="application/octet-stream" sparkle:edSignature="{sig}"/>
    </item>
  </channel>
</rss>"#,
                len = zip.len()
            );
        }
        Some("report-keygen") => {
            let path = a.get(2).context("key file")?;
            if std::path::Path::new(path).exists() {
                bail!("{path} exists");
            }
            let (private, public) = glide_core::crypto::report_keypair();
            std::fs::write(path, URL_SAFE_NO_PAD.encode(private))?;
            println!("{}", URL_SAFE_NO_PAD.encode(public));
        }
        Some("open-report") => {
            let s = std::fs::read_to_string(a.get(2).context("key file")?)?;
            let private: [u8; 32] = URL_SAFE_NO_PAD.decode(s.trim())?.try_into().map_err(|_| anyhow::anyhow!("bad key"))?;
            let sealed = match a.get(3) {
                Some(f) => std::fs::read(f)?,
                None => {
                    let mut b = Vec::new();
                    std::io::Read::read_to_end(&mut std::io::stdin(), &mut b)?;
                    b
                }
            };
            let plain = glide_core::crypto::open_report(&private, &sealed)?;
            let v: serde_json::Value = serde_json::from_slice(&plain)?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        _ => bail!("usage: glide-release keygen|pubkey|sign-windows|sign-mac|report-keygen|open-report ..."),
    }
    Ok(())
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
