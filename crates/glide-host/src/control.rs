//! Control socket between a Mac or Linux host service and the app that
//! manages it (Glide's Sharing settings), and the CLI (`--status` and the
//! like). The requests and answers are the JSON the Windows tray sends over
//! its pipe (win/control.rs), one line each way per connection, on a Unix
//! socket only the user can open.

use crate::server::Host;
use anyhow::{Context, Result};
use glide_core::format_id;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Platform requests beyond the shared ones ("request_permissions" on the
/// Mac…), and what a platform adds to the status. Return None for a request
/// it doesn't know.
pub trait Extra: Send + Sync + 'static {
    fn status(&self) -> Value {
        json!({})
    }
    fn handle(&self, _host: &Host, _req: &Value) -> Option<Result<()>> {
        None
    }
}

/// No platform additions.
pub struct NoExtra;
impl Extra for NoExtra {}

pub fn status_json(host: &Host, extra: &dyn Extra) -> Value {
    let st = host.status().borrow().clone();
    let cfg = host.store().snapshot();
    let mut v = json!({
        "id": format_id(&st.id),
        "online": st.online,
        "error": st.error,
        "session": st.session,
        "ssh": st.tunnels,
        "has_password": host.store().password().is_some(),
        "allow_new_devices": cfg.allow_new_devices,
        "devices": cfg.trusted.iter().map(|t| json!({"key": t.key, "name": t.name, "added": t.added, "last_seen": t.last_seen})).collect::<Vec<_>>(),
        "version": glide_core::VERSION,
        "auto_update": cfg.auto_update,
        "relay": cfg.relay,
        "built_in_relay": glide_core::BUILT_IN_RELAY,
    });
    if let (Some(obj), Value::Object(more)) = (v.as_object_mut(), extra.status()) {
        obj.extend(more);
    }
    v
}

pub fn handle(host: &Host, extra: &dyn Extra, req: &Value) -> Value {
    let store = host.store();
    let result = match req["cmd"].as_str() {
        Some("status") => Ok(()),
        Some("set_password") => {
            let pw = req["password"].as_str().unwrap_or("");
            if !pw.is_empty() && pw.trim().chars().count() < 6 {
                return json!({"error": "Use at least 6 characters."});
            }
            store.set_password(pw)
        }
        Some("set_allow_new") => store.update(|c| c.allow_new_devices = req["value"].as_bool().unwrap_or(true)),
        Some("set_auto_update") => store.update(|c| c.auto_update = req["value"].as_bool().unwrap_or(true)),
        Some("forget") => store.forget_device(req["key"].as_str().unwrap_or("")),
        Some("disconnect") => {
            host.disconnect("Disconnected from the computer");
            Ok(())
        }
        Some("set_relay") => {
            let url = req["url"].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return json!({"error": "Relay must be an http(s) URL."});
            }
            let r = store.update(|c| c.relay = url);
            host.reconnect();
            r
        }
        _ => match extra.handle(host, req) {
            Some(r) => r,
            None => return json!({"error": "unknown command"}),
        },
    };
    match result {
        Ok(()) => status_json(host, extra),
        Err(e) => json!({"error": format!("{e:#}")}),
    }
}

/// Serves requests on `path` until the process ends. The socket's folder is
/// made private to the user first.
pub fn serve(host: Arc<Host>, path: PathBuf, extra: Arc<dyn Extra>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let (host, extra) = (host.clone(), extra.clone());
            std::thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut line = String::new();
                let mut reader = BufReader::new(&conn);
                if reader.read_line(&mut line).is_ok() {
                    let req: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                    let resp = handle(&host, &*extra, &req);
                    let mut w = &conn;
                    let _ = w.write_all(format!("{resp}\n").as_bytes());
                }
            });
        }
    })?;
    Ok(())
}

/// Sends one request to a running service and returns its answer.
pub fn request(path: &Path, req: &Value) -> Result<Value> {
    let mut conn = UnixStream::connect(path).context("Glide's sharing service isn't running")?;
    conn.set_read_timeout(Some(Duration::from_secs(15)))?;
    conn.write_all(format!("{req}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(&conn).read_line(&mut line)?;
    Ok(serde_json::from_str(line.trim())?)
}

/// The CLI side of `--status`, `--set-password` (the password comes on
/// stdin, so it never shows in a process list), `--set-relay URL`,
/// `--allow-new-devices on|off`, `--disconnect` and `--check-update`.
/// Prints the service's answer as JSON. Returns None for another argument.
pub fn cli(args: &[String], path: &Path) -> Option<Result<()>> {
    let req = match args.get(1).map(String::as_str)? {
        "--status" => json!({"cmd": "status"}),
        "--set-password" => {
            let mut pw = String::new();
            if let Err(e) = std::io::stdin().read_line(&mut pw) {
                return Some(Err(e.into()));
            }
            json!({"cmd": "set_password", "password": pw.trim_end_matches(['\r', '\n'])})
        }
        "--set-relay" => json!({"cmd": "set_relay", "url": args.get(2).cloned().unwrap_or_default()}),
        "--allow-new-devices" => json!({"cmd": "set_allow_new", "value": args.get(2).map(String::as_str) != Some("off")}),
        "--disconnect" => json!({"cmd": "disconnect"}),
        "--check-update" => json!({"cmd": "check_update"}),
        _ => return None,
    };
    Some(request(path, &req).map(|v| println!("{v}")))
}
