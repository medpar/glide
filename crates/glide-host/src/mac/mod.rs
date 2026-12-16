//! macOS host: the sharing helper inside Glide.app. launchd runs it as a
//! per-user agent (`--service`); it captures with ScreenCaptureKit, encodes
//! with VideoToolbox and injects input with Quartz events, all in this one
//! process (input on its own thread, so it never waits on video).

mod audio;
mod capture;
mod clipboard;
mod cursor;
mod desk;
mod display;
mod engine;
mod input;
mod net;
mod power;
mod sys;
mod vt;

use crate::control::Extra;
use crate::engine::{AgentEvent, Backend, EngineLink};
use crate::server::Host;
use anyhow::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const USAGE: &str = "usage: glide --service [--synthetic] | --status | --set-password (on stdin) | --set-relay URL | \
--allow-new-devices on|off | --disconnect | --check-update | --console [--synthetic] [--config PATH] [--relay URL] [--password PW]";

/// Set in the helpers of the real host (not the synthetic one), which then
/// use the Mac's clipboard, Downloads and Finder for files.
const DESK_ENV: &str = "GLIDE_MAC_DESK";

pub fn main(args: &[String]) -> Result<()> {
    let paths = paths();
    if args.get(1).map(String::as_str) == Some("--service") {
        // --synthetic streams a test pattern, so the app can be tested without
        // the permissions the real capture needs.
        let real = !args.iter().any(|a| a == "--synthetic");
        let backend: Arc<dyn Backend> = if real { backend()? } else { Arc::new(crate::synthetic::SyntheticBackend) };
        watch_for_update(paths.socket.clone());
        return crate::service::run(&paths, backend, Arc::new(MacExtra { real }));
    }
    match crate::control::cli(args, &paths.socket) {
        Some(result) => result,
        None => {
            eprintln!("{USAGE}");
            Ok(())
        }
    }
}

/// The service's files: settings and the control socket in Glide's own
/// folder, logs where Console.app looks for them.
fn paths() -> crate::service::Paths {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = home.join("Library/Application Support/Glide/Host");
    crate::service::Paths { config: dir.join("config.json"), socket: dir.join("control.sock"), logs: home.join("Library/Logs/Glide") }
}

static REAL: AtomicBool = AtomicBool::new(false);

/// The real host. Called once at startup, before any other thread runs.
pub fn backend() -> Result<Arc<dyn Backend>> {
    REAL.store(true, Ordering::Relaxed);
    // The SSH and files helpers inherit these: the user's own login shell
    // (launchd's environment may not name it), and the Mac's desk.
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        if let Some(shell) = sys::login_shell() {
            std::env::set_var("SHELL", shell);
        }
        std::env::set_var(DESK_ENV, "1");
    }
    Ok(Arc::new(MacBackend))
}

/// The desktop's clipboard and file manager for file transfer, in the real
/// host's files helper; None keeps the plain folders the synthetic host uses.
pub fn desk() -> Option<Arc<dyn crate::files::Desk>> {
    std::env::var_os(DESK_ENV).map(|_| Arc::new(desk::MacDesk::new()) as Arc<dyn crate::files::Desk>)
}

/// This Mac's network adapters for Wake on LAN; None keeps the synthetic
/// host's made-up adapter.
pub fn wake_adapters() -> Option<Vec<glide_core::WakeAdapter>> {
    REAL.load(Ordering::Relaxed).then(net::wake_adapters)
}

struct MacBackend;

impl Backend for MacBackend {
    fn host_info(&self) -> glide_core::HostInfo {
        engine::host_info(0)
    }

    fn open(&self) -> Result<EngineLink> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let emit: engine::Emit = Arc::new(move |e: AgentEvent| {
            let _ = ev_tx.send(e);
        });
        let main = display::list().first().map(|d| d.bounds).unwrap_or_default();
        let input = input::spawn(main);
        let link = engine::Link { tx: tx.clone(), input: input.clone() };
        let emit2 = emit.clone();
        std::thread::Builder::new().name("engine".into()).spawn(move || {
            if let Err(e) = engine::run(rx, tx, emit, input) {
                emit2(AgentEvent::Exited(format!("{e:#}")));
            }
        })?;
        Ok(EngineLink { cmd: Box::new(link), events: ev_rx })
    }
}

/// The Mac's additions to the control socket: its permissions, what keeps
/// it from sharing the screen, and a way to ask for the permissions.
struct MacExtra {
    real: bool,
}

impl Extra for MacExtra {
    fn status(&self) -> Value {
        if !self.real {
            return json!({});
        }
        let (screen, access) = (sys::screen_capture_allowed(), sys::accessibility_allowed());
        let mut v = json!({"permissions": {"screen_recording": screen, "accessibility": access}});
        let problem = if !screen {
            Some("Glide Host can't see this Mac's screen until it's allowed in System Settings › Privacy & Security › Screen & System Audio Recording.".to_string())
        } else if !access {
            Some("Glide Host can't control this Mac until it's allowed in System Settings › Privacy & Security › Accessibility.".to_string())
        } else {
            engine::PROBLEM.lock().unwrap().clone()
        };
        if let Some(p) = problem {
            v["problem"] = json!(p);
        }
        v
    }

    fn handle(&self, host: &Host, req: &Value) -> Option<Result<()>> {
        match req["cmd"].as_str()? {
            "request_permissions" => {
                if self.real {
                    sys::request_permissions();
                }
                Some(Ok(()))
            }
            // Glide.app (Sparkle) updates the helper; the service only has to
            // make way for a new copy once nobody is connected.
            "check_update" => {
                let st = host.status().borrow().clone();
                if st.session.is_none() && st.tunnels == 0 && exe_replaced() {
                    restart_soon();
                }
                Some(Ok(()))
            }
            _ => None,
        }
    }
}

/// A file's identity: device, inode, size and modification time.
type FileId = (u64, u64, u64, i64);

/// The executable this process started from.
fn exe_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.size(), m.mtime()))
}

static STARTED_AS: std::sync::OnceLock<(PathBuf, Option<FileId>)> = std::sync::OnceLock::new();

/// Whether another file now sits where this process's executable was (a
/// half-finished update, with no file there, doesn't count).
fn exe_replaced() -> bool {
    let Some((path, Some(id))) = STARTED_AS.get() else { return false };
    exe_id(path).is_some_and(|now| now != *id)
}

/// Exits after answering the request; launchd starts the new copy.
fn restart_soon() {
    tracing::info!("Glide Host was updated; restarting");
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(500));
        std::process::exit(0);
    });
}

/// When Sparkle replaces Glide.app, the helper inside it is a new file: once
/// nobody is connected, this copy exits and launchd starts the new one.
fn watch_for_update(socket: PathBuf) {
    let Ok(exe) = std::env::current_exe() else { return };
    let id = exe_id(&exe);
    let _ = STARTED_AS.set((exe, id));
    let _ = std::thread::Builder::new().name("update-watch".into()).spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(30));
            if !exe_replaced() {
                continue;
            }
            // Asked through the control socket, which knows the sessions.
            let idle = crate::control::request(&socket, &json!({"cmd": "status"}))
                .is_ok_and(|st| st["session"].is_null() && st["ssh"].as_u64() == Some(0));
            if idle {
                tracing::info!("Glide Host was updated; restarting");
                std::process::exit(0);
            }
        }
    });
}
