//! Builds the Glide Camera DLL (crates/glide-camera) for Windows so glide.exe
//! can carry it: Windows' Frame Server loads it as a separate DLL, which one
//! executable can't be. It is built with its own target directory, since this
//! build already holds the workspace's.
//!
//! GLIDE_NO_CAMERA=1 skips it; glide.exe then reports the camera unavailable.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../glide-camera/src");
    println!("cargo:rerun-if-changed=../glide-camera/Cargo.toml");
    println!("cargo:rerun-if-env-changed=GLIDE_NO_CAMERA");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    for (arch, file) in [("x86_64", "camera-x64.dll"), ("aarch64", "camera-arm64.dll")] {
        let dest = out.join(file);
        let built = target_os == "windows" && std::env::var_os("GLIDE_NO_CAMERA").is_none() && build(arch, &out).map(|dll| std::fs::copy(&dll, &dest)).is_some();
        if !built {
            // An empty file: no camera for this architecture.
            std::fs::write(&dest, b"").unwrap();
        }
    }
}

/// Builds the DLL for `arch` and returns its path, or None (with a warning)
/// when this toolchain can't.
fn build(arch: &str, out: &Path) -> Option<PathBuf> {
    let target = format!("{arch}-pc-windows-msvc");
    let main_target = std::env::var("TARGET").unwrap_or_default();
    if target != main_target && !std_installed(&target) {
        if arch == "aarch64" && std::env::var("PROFILE").as_deref() == Ok("release") {
            println!("cargo:warning=Glide Camera isn't built for ARM PCs: rustup target add {target}");
        }
        return None;
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let target_dir = out.join("camera-target");
    // The DLL runs inside Frame Server, so it carries its own C runtime.
    let mut flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if target != main_target {
        flags.clear();
    }
    if !flags.is_empty() {
        flags.push('\x1f');
    }
    flags.push_str("-Ctarget-feature=+crt-static");
    let status = Command::new(cargo)
        .args(["build", "--release", "-p", "glide-camera", "--target", &target, "--target-dir"])
        .arg(&target_dir)
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .status();
    let dll = target_dir.join(&target).join("release").join("glide_camera.dll");
    match status {
        Ok(s) if s.success() && dll.exists() => Some(dll),
        Ok(s) => {
            println!("cargo:warning=Glide Camera build for {target} failed ({s})");
            None
        }
        Err(e) => {
            println!("cargo:warning=Glide Camera build for {target} failed: {e}");
            None
        }
    }
}

fn std_installed(target: &str) -> bool {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    Command::new(rustc)
        .args(["--print", "sysroot"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|root| Path::new(root.trim()).join("lib/rustlib").join(target).join("lib").exists())
}
