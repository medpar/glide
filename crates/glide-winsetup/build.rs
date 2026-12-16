//! Gives the setup its manifest (run as the person, never elevated: Windows
//! elevates a program called "Setup" that doesn't say so) and Glide's icon,
//! as a resource file the linker takes (link.exe and lld-link both do).

use std::path::PathBuf;

const ICON: &str = "../../windows/GlideConnect/Assets/Glide.ico";
const MANIFEST: &str = "setup.manifest";

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_MANIFEST: u16 = 24;
const EN_US: u16 = 0x0409;

fn main() {
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-changed={MANIFEST}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = std::fs::read(ICON).expect("Glide.ico");
    let manifest = std::fs::read(MANIFEST).expect("setup.manifest");
    let mut res = Vec::new();
    // A .res file starts with an empty entry.
    entry(&mut res, 0, 0, 0, 0, &[]);
    let le16 = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let le32 = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let count = le16(&ico, 4) as usize;
    // The .ico's directory, with resource ids in place of file offsets.
    let mut group = ico[..6].to_vec();
    for i in 0..count {
        let d = &ico[6 + 16 * i..22 + 16 * i];
        let (size, offset) = (le32(d, 8) as usize, le32(d, 12) as usize);
        let id = (i + 1) as u16;
        entry(&mut res, RT_ICON, id, 0x1010, EN_US, &ico[offset..offset + size]);
        group.extend_from_slice(&d[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut res, RT_GROUP_ICON, 1, 0x1030, EN_US, &group);
    entry(&mut res, RT_MANIFEST, 1, 0x0030, EN_US, &manifest);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("setup.res");
    std::fs::write(&out, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// One resource with a numeric type and name.
fn entry(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    for v in [0xFFFF, kind, 0xFFFF, id] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&language.to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
