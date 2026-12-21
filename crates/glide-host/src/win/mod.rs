//! Windows host: service, session agent, tray and installer.

pub mod agent;
pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod control;
pub mod cursor;
pub mod desktop;
pub mod devices;
pub mod files;
pub mod display;
pub mod dpapi;
pub mod engine;
pub mod icon;
pub mod input;
pub mod install;
pub mod localkeys;
pub mod mft;
pub mod pipe;
pub mod power;
pub mod selfcheck;
pub mod service;
#[cfg(target_env = "msvc")]
pub mod tray;
pub mod update;
pub mod vaudio;
pub mod vdisplay;

#[cfg(not(target_env = "msvc"))]
pub mod tray {
    pub fn run(_show: bool) -> anyhow::Result<()> {
        anyhow::bail!("the tray needs the MSVC build")
    }
}

use crate::engine::{AgentEvent, Backend, EngineLink};
use std::os::windows::process::CommandExt;
use std::sync::Arc;

/// Engine in a thread of this process (console mode, tests).
pub struct InProcessBackend;

impl InProcessBackend {
    pub fn new() -> InProcessBackend {
        InProcessBackend
    }
}

impl Backend for InProcessBackend {
    fn host_info(&self) -> glide_core::HostInfo {
        engine::host_info()
    }

    fn open(&self) -> anyhow::Result<EngineLink> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let emit: engine::Emit = Arc::new(move |e: AgentEvent| {
            let _ = ev_tx.send(e);
        });
        let emit2 = emit.clone();
        std::thread::Builder::new().name("engine".into()).spawn(move || {
            if let Err(e) = engine::run(cmd_rx, emit) {
                emit2(AgentEvent::Exited(format!("{e:#}")));
            }
        })?;
        Ok(EngineLink { cmd: Box::new(cmd_tx), events: ev_rx })
    }
}

pub const CONTROL_PIPE: &str = r"\\.\pipe\glide-control";

pub fn data_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into())).join("Glide")
}

fn user_dir() -> std::path::PathBuf {
    std::env::var("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir()).join("Glide")
}

pub fn init_logging(name: &str, dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,quinn=warn,wry=warn".into());
    match tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(name)
        .filename_suffix("log")
        .max_log_files(5)
        .build(dir)
    {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            std::mem::forget(guard);
            let _ = tracing_subscriber::fmt().with_writer(writer).with_ansi(false).with_env_filter(filter).try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
}

pub fn attach_console() {
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}

pub fn dark_mode() -> bool {
    use windows::Win32::System::Registry::*;
    let mut v = 1u32;
    let mut size = 4u32;
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            windows::core::w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        );
    }
    v == 0
}

fn message(text: &str, error: bool) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let t = windows::core::HSTRING::from(text);
    unsafe {
        MessageBoxW(None, &t, windows::core::w!("Glide"), if error { MB_ICONERROR } else { MB_ICONINFORMATION } | MB_OK);
    }
}

fn hidden(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd.creation_flags(0x0800_0000)
}

/// Start the tray from the installed executable once this process has exited.
pub fn relaunch_tray_after_exit() {
    let exe = install::installed_exe();
    let _ = hidden(std::process::Command::new("cmd").raw_arg(format!(
        "/C ping 127.0.0.1 -n 3 > nul & start \"\" \"{}\" --tray",
        exe.display()
    )))
    .spawn();
}

pub fn main(args: &[String]) -> anyhow::Result<()> {
    match args.get(1).map(String::as_str) {
        Some("--service") => {
            init_logging("service", &data_dir().join("logs"));
            service::run_dispatcher()
        }
        Some("--agent") => {
            init_logging("agent", &data_dir().join("logs"));
            let name = args.get(2).cloned().unwrap_or_default();
            let r = agent::run(&name);
            if let Err(e) = &r {
                tracing::error!("agent failed: {e:#}");
            }
            r
        }
        Some("--camera") => {
            init_logging("camera", &data_dir().join("logs"));
            devices::camera_main(args)
        }
        Some("--self-check") => {
            init_logging("selfcheck", &data_dir().join("logs"));
            let out = args.get(2).cloned().unwrap_or_else(|| data_dir().join("selfcheck.json").display().to_string());
            selfcheck::probe_main(&out)
        }
        Some("--tray") => {
            init_logging("tray", &user_dir().join("logs"));
            tray::run(args.iter().any(|a| a == "--show"))
        }
        Some("--install") => {
            init_logging("install", &data_dir().join("logs"));
            // From the Glide app (Settings > Sharing), or as it was installed before.
            let with_app = args.iter().any(|a| a == "--with-app") || install::with_app();
            if let Err(e) = install::install(with_app) {
                tracing::error!("install failed: {e:#}");
                message(&format!("Glide couldn't be installed.\n\n{e:#}"), true);
                std::process::exit(1);
            }
            Ok(())
        }
        Some(cmd @ ("--status" | "--set-password" | "--set-relay" | "--disconnect" | "--check-update")) => {
            attach_console();
            let req = match cmd {
                "--status" => serde_json::json!({"cmd": "status"}),
                "--set-password" => serde_json::json!({"cmd": "set_password", "password": args.get(2).cloned().unwrap_or_default()}),
                "--set-relay" => serde_json::json!({"cmd": "set_relay", "url": args.get(2).cloned().unwrap_or_default()}),
                "--check-update" => serde_json::json!({"cmd": "check_update"}),
                _ => serde_json::json!({"cmd": "disconnect"}),
            };
            let resp = pipe::request(&req)?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
            if resp.get("error").is_some_and(|e| !e.is_null()) && resp.get("id").is_none() {
                std::process::exit(1);
            }
            Ok(())
        }
        Some("--uninstall") => {
            // --quiet: no message (the app asks); --keep-data: the ID, password
            // and paired devices stay for when sharing is turned on again.
            let quiet = args.iter().any(|a| a == "--quiet");
            let keep_data = args.iter().any(|a| a == "--keep-data");
            if !install::is_elevated() {
                let mut a = String::from("--uninstall");
                if quiet {
                    a.push_str(" --quiet");
                }
                if keep_data {
                    a.push_str(" --keep-data");
                }
                install::run_elevated(&a)?;
                return Ok(());
            }
            install::uninstall(keep_data)?;
            if !quiet {
                message("Glide was removed from this PC.", false);
            }
            Ok(())
        }
        _ => launcher(),
    }
}

/// Double-click: install or upgrade if needed, then open the window.
fn launcher() -> anyhow::Result<()> {
    init_logging("launcher", &user_dir().join("logs"));
    let installed = install::is_installed();
    let outdated = installed
        && install::installed_version().is_none_or(|v| update::newer(glide_core::VERSION, &v));
    if !installed || outdated {
        let ok = if install::is_elevated() {
            install::install(install::with_app()).map_err(|e| {
                message(&format!("Glide couldn't be installed.\n\n{e:#}"), true);
                e
            })?;
            true
        } else {
            match install::run_elevated("--install") {
                Ok(0) => true,
                Ok(_) => false,
                Err(_) => {
                    message("Glide needs administrator permission to install its service.", true);
                    false
                }
            }
        };
        if !ok {
            return Ok(());
        }
    }
    let exe = install::installed_exe();
    let me = std::env::current_exe()?;
    if install::is_elevated() {
        // Don't run the window elevated: let Explorer start it as the user.
        let _ = std::process::Command::new("explorer.exe").arg(&exe).spawn();
        return Ok(());
    }
    if me.canonicalize().ok() == exe.canonicalize().ok() {
        init_logging("tray", &user_dir().join("logs"));
        return tray::run(true);
    }
    std::process::Command::new(&exe).args(["--tray", "--show"]).spawn()?;
    Ok(())
}
