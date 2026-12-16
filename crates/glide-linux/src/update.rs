//! Updates. The host binary next to this app (`glide --self-update`) checks
//! the signed manifest, downloads and installs; the sharing service does the
//! same on its own while it runs.

use crate::app;
use crate::sharing;
use std::path::PathBuf;

/// The folder Glide is installed in (`~/.local/lib/glide`).
fn install_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.canonicalize().ok()?.parent().map(PathBuf::from)
}

fn host_binary() -> Option<PathBuf> {
    install_dir().map(|d| d.join("glide")).filter(|p| p.is_file())
}

/// The version the installed files are, which a finished update changes.
fn installed_version() -> Option<String> {
    let v = std::fs::read_to_string(install_dir()?.join("version")).ok()?;
    Some(v.trim().to_string()).filter(|v| !v.is_empty())
}

/// At launch: when sharing is off, nothing else keeps Glide up to date.
pub fn at_launch() {
    if !app::get().store.borrow().settings.auto_update {
        return;
    }
    let Some(glide) = host_binary() else { return };
    gtk::glib::spawn_future_local(async move {
        if sharing::service_enabled().await {
            return;
        }
        let path = glide.to_string_lossy().to_string();
        let (ok, out) = sharing::run(&[&path, "--self-update"]).await;
        if !ok {
            eprintln!("glide: update check: {out}");
        }
    });
}

/// "Check Now": through the service when it runs, else with the host binary.
pub async fn check_now() -> String {
    let before = installed_version();
    if let Ok(s) = sharing::control(serde_json::json!({"cmd": "check_update"})).await {
        if let Some(e) = s["error"].as_str() {
            return format!("Couldn't check for updates: {e}");
        }
        return match s["update"].as_str().filter(|u| !u.is_empty()) {
            Some(u) => u.to_string(),
            None => "Checking for updates…".into(),
        };
    }
    let Some(glide) = host_binary() else {
        return "Updates are installed with install.sh in this copy of Glide.".into();
    };
    let path = glide.to_string_lossy().to_string();
    let (ok, out) = sharing::run(&[&path, "--self-update"]).await;
    if !ok {
        eprintln!("glide: update check: {out}");
        return "Couldn't check for updates.".into();
    }
    match installed_version() {
        Some(v) if Some(&v) != before.as_ref() && v != glide_core::VERSION => {
            format!("Glide {v} is installed. Quit and open Glide again to use it.")
        }
        _ => "Glide is up to date.".into(),
    }
}
