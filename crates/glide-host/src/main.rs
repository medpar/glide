//! Glide host.
//!
//! Windows: `glide.exe` installs itself as a service on first run and opens the
//! settings window afterwards; `--service`, `--agent` and `--tray` are the
//! roles it starts itself in. Everywhere: `--console [--synthetic]` runs a
//! host in the foreground (used for tests).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg_attr(not(windows), allow(dead_code))]
mod clipimage;
mod config;
mod devices;
mod files;
mod wake;
mod engine;
mod h264;
mod server;
mod ssh;
mod synthetic;
#[cfg(windows)]
mod win;

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--console") => console(&args),
        Some("--ssh-session") => ssh::helper_main(),
        Some("--files-session") => files::helper_main(),
        Some("--version") => {
            #[cfg(windows)]
            win::attach_console();
            println!("{}", glide_core::VERSION);
            Ok(())
        }
        #[cfg(windows)]
        Some(_) | None => win::main(&args),
        #[cfg(not(windows))]
        _ => {
            eprintln!("usage: glide --console [--synthetic] [--config PATH] [--relay URL] [--password PW]");
            Ok(())
        }
    }
}

fn console(args: &[String]) -> Result<()> {
    #[cfg(windows)]
    win::attach_console();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,quinn=warn".into()),
        )
        .init();
    glide_core::install_crypto_provider();
    let path = arg_value(args, "--config").map(PathBuf::from).unwrap_or_else(default_console_config);
    let store = config::ConfigStore::open(&path).with_context(|| format!("opening {}", path.display()))?;
    if let Some(relay) = arg_value(args, "--relay") {
        store.update(|c| c.relay = relay)?;
    }
    if let Some(pw) = arg_value(args, "--password") {
        store.set_password(&pw)?;
    }
    let cfg = store.snapshot();
    println!("Glide host {}  ID {}  relay {}", glide_core::VERSION, glide_core::format_id(&cfg.host_id), cfg.relay);
    let backend: Arc<dyn engine::Backend> = if args.iter().any(|a| a == "--synthetic") {
        Arc::new(synthetic::SyntheticBackend)
    } else {
        platform_backend()?
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let host = server::Host::new(store, backend);
        host.run().await;
    });
    Ok(())
}

fn default_console_config() -> PathBuf {
    std::env::current_dir().unwrap_or_default().join("glide-host.json")
}

#[cfg(windows)]
fn platform_backend() -> Result<Arc<dyn engine::Backend>> {
    Ok(Arc::new(win::InProcessBackend::new()))
}

#[cfg(not(windows))]
fn platform_backend() -> Result<Arc<dyn engine::Backend>> {
    Ok(Arc::new(synthetic::SyntheticBackend))
}
