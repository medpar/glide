//! The app inside GlideSetup.exe, glide.exe (which shares the PC) included:
//! a zip appended to this program, then the zip's length (u64,
//! little-endian) and a tag, as
//! scripts/package-windows-client.sh packs it. The zip stores its files
//! uncompressed and is itself compressed with xz, which packs the app's
//! many similar DLLs far smaller than a zip compressing each file alone.

use anyhow::{Context, Result, bail, ensure};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const TAG: &[u8; 8] = b"GlideApp";

/// This program on its own, and the zip appended to it; None for the
/// program alone (as installed: the uninstaller).
pub fn split(exe: &[u8]) -> Option<(&[u8], &[u8])> {
    let n = exe.len();
    if n < 16 || &exe[n - 8..] != TAG {
        return None;
    }
    let len = usize::try_from(u64::from_le_bytes(exe[n - 16..n - 8].try_into().ok()?)).ok()?;
    let start = (n - 16).checked_sub(len)?;
    Some((&exe[..start], &exe[start..n - 16]))
}

const XZ_MAGIC: &[u8] = b"\xFD7zXZ\x00";

/// The zip from the payload: as it is, or out of its xz.
pub fn unpack(payload: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    if !payload.starts_with(XZ_MAGIC) {
        return Ok(std::borrow::Cow::Borrowed(payload));
    }
    let mut out = Vec::with_capacity(payload.len() * 4);
    lzma_rs::xz_decompress(&mut std::io::BufReader::new(payload), &mut out).map_err(|e| anyhow::anyhow!("damaged setup: {e:?}"))?;
    Ok(std::borrow::Cow::Owned(out))
}

fn le16(b: &[u8], at: usize) -> Result<usize> {
    let s = b.get(at..at + 2).context("zip cut short")?;
    Ok(u16::from_le_bytes([s[0], s[1]]) as usize)
}

fn le32(b: &[u8], at: usize) -> Result<usize> {
    let s = b.get(at..at + 4).context("zip cut short")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
}

/// Where an entry goes under `dir`; never outside it.
fn target(dir: &Path, name: &str) -> Result<PathBuf> {
    let rel = Path::new(name);
    ensure!(
        !name.contains(['\\', ':']) && rel.components().all(|c| matches!(c, Component::Normal(_))),
        "unexpected path in the setup: {name}"
    );
    Ok(dir.join(rel))
}

/// Writes every file in `zip` under `dir`; the bytes written.
pub fn extract(zip: &[u8], dir: &Path) -> Result<u64> {
    extract_matching(zip, dir, &|_| true)
}

/// Writes the files in `zip` whose names `keep` accepts under `dir`.
pub fn extract_matching(zip: &[u8], dir: &Path, keep: &dyn Fn(&str) -> bool) -> Result<u64> {
    const END: &[u8] = b"PK\x05\x06";
    let lowest = zip.len().saturating_sub(22 + 0xFFFF);
    let end = (lowest..=zip.len().saturating_sub(22)).rev().find(|&i| zip[i..].starts_with(END)).context("no zip in the setup")?;
    let count = le16(zip, end + 10)?;
    let mut at = le32(zip, end + 16)?;
    let mut total = 0u64;
    std::fs::create_dir_all(dir)?;
    for _ in 0..count {
        ensure!(zip.get(at..at + 4) == Some(b"PK\x01\x02"), "damaged zip directory");
        let method = le16(zip, at + 10)?;
        let crc = le32(zip, at + 16)? as u32;
        let (packed, size) = (le32(zip, at + 20)?, le32(zip, at + 24)?);
        let (name_len, extra_len, comment_len) = (le16(zip, at + 28)?, le16(zip, at + 30)?, le16(zip, at + 32)?);
        let local = le32(zip, at + 42)?;
        let name = std::str::from_utf8(zip.get(at + 46..at + 46 + name_len).context("zip cut short")?)?;
        at += 46 + name_len + extra_len + comment_len;
        if let Some(folder) = name.strip_suffix('/') {
            std::fs::create_dir_all(target(dir, folder)?)?;
            continue;
        }
        let path = target(dir, name)?;
        if !keep(name) {
            continue;
        }
        ensure!(zip.get(local..local + 4) == Some(b"PK\x03\x04"), "damaged zip entry: {name}");
        let start = local + 30 + le16(zip, local + 26)? + le16(zip, local + 28)?;
        let data = zip.get(start..start + packed).context("zip cut short")?;
        let bytes = match method {
            0 => data.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(size);
                flate2::read::DeflateDecoder::new(data).read_to_end(&mut out)?;
                out
            }
            m => bail!("unsupported compression {m}: {name}"),
        };
        let mut sum = flate2::Crc::new();
        sum.update(&bytes);
        ensure!(bytes.len() == size && sum.sum() == crc, "damaged file in the setup: {name}");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
        total += size as u64;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A zip as Python's zipfile writes one: deflated files, a folder entry.
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut dir) = (Vec::new(), Vec::new());
        for (name, data) in files {
            let packed = if name.ends_with('/') {
                Vec::new()
            } else {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            };
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let method: u16 = if name.ends_with('/') { 0 } else { 8 };
            let common = |b: &mut Vec<u8>| {
                b.extend_from_slice(&20u16.to_le_bytes());
                b.extend_from_slice(&0u16.to_le_bytes());
                b.extend_from_slice(&method.to_le_bytes());
                b.extend_from_slice(&[0; 4]);
                b.extend_from_slice(&crc.sum().to_le_bytes());
                b.extend_from_slice(&(packed.len() as u32).to_le_bytes());
                b.extend_from_slice(&(data.len() as u32).to_le_bytes());
                b.extend_from_slice(&(name.len() as u16).to_le_bytes());
                b.extend_from_slice(&0u16.to_le_bytes());
            };
            dir.extend_from_slice(b"PK\x01\x02\x14\x00");
            common(&mut dir);
            // Comment length, disk, attributes; then where the entry is.
            dir.extend_from_slice(&[0; 10]);
            dir.extend_from_slice(&(out.len() as u32).to_le_bytes());
            dir.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b"PK\x03\x04");
            common(&mut out);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&packed);
        }
        let start = out.len() as u32;
        out.extend_from_slice(&dir);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(dir.len() as u32).to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glide-winsetup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_appended_app_unpacks() {
        let app = zip(&[("GlideConnect.exe", b"MZ app"), ("Assets/", b""), ("Assets/Glide.png", &[7; 5000])]);
        let mut exe = b"MZ setup".to_vec();
        exe.extend_from_slice(&app);
        exe.extend_from_slice(&(app.len() as u64).to_le_bytes());
        exe.extend_from_slice(TAG);
        let (stub, payload) = split(&exe).unwrap();
        assert_eq!(stub, b"MZ setup");
        let dir = temp("unpack");
        assert_eq!(extract(payload, &dir).unwrap(), 5006);
        assert_eq!(std::fs::read(dir.join("GlideConnect.exe")).unwrap(), b"MZ app");
        assert_eq!(std::fs::read(dir.join("Assets").join("Glide.png")).unwrap(), vec![7; 5000]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_file_comes_out_alone() {
        let app = zip(&[("GlideConnect.exe", b"MZ app"), ("glide.exe", b"MZ host")]);
        let dir = temp("one");
        assert_eq!(extract_matching(&app, &dir, &|n| n == "glide.exe").unwrap(), 7);
        assert_eq!(std::fs::read(dir.join("glide.exe")).unwrap(), b"MZ host");
        assert!(!dir.join("GlideConnect.exe").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_xz_payload_unpacks() {
        let app = zip(&[("GlideConnect.exe", b"MZ app app app app")]);
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut std::io::BufReader::new(&app[..]), &mut xz).unwrap();
        assert!(xz.starts_with(XZ_MAGIC));
        assert_eq!(&*unpack(&xz).unwrap(), &app[..]);
        assert_eq!(&*unpack(&app).unwrap(), &app[..]);
        let dir = temp("xz");
        assert_eq!(extract(&unpack(&xz).unwrap(), &dir).unwrap(), 18);
        std::fs::remove_dir_all(dir).unwrap();
        let mut cut = xz.clone();
        cut.truncate(xz.len() - 9);
        assert!(unpack(&cut).is_err());
    }

    #[test]
    fn the_program_alone_has_no_app() {
        assert!(split(b"MZ setup").is_none());
        assert!(split(&[0; 4]).is_none());
        let mut lying = b"MZ".to_vec();
        lying.extend_from_slice(&1000u64.to_le_bytes());
        lying.extend_from_slice(TAG);
        assert!(split(&lying).is_none());
    }

    #[test]
    fn nothing_lands_outside_the_folder() {
        let dir = temp("escape");
        for name in ["../evil.exe", "/abs.exe", "a/../../evil.exe", "C:/evil.exe", "a\\..\\evil.exe"] {
            assert!(extract(&zip(&[(name, b"x")]), &dir).is_err(), "{name}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damage_is_noticed() {
        let mut z = zip(&[("a.txt", b"hello hello hello")]);
        let at = 30 + "a.txt".len() + 2;
        z[at] ^= 0xFF;
        assert!(extract(&z, &temp("damage")).is_err());
    }
}
