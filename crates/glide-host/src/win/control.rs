//! Control pipe between the service and the tray app (JSON requests).

use super::pipe::{Pipe, SDDL_CONTROL};
use crate::server::Host;
use glide_core::format_id;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub fn spawn_server(host: Arc<Host>) {
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            loop {
                let pipe = match Pipe::server(super::CONTROL_PIPE, SDDL_CONTROL, false) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("control pipe: {e:#}");
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                if pipe.accept(None).is_err() {
                    continue;
                }
                let host = host.clone();
                std::thread::spawn(move || {
                    if let Ok(req) = pipe.read_frame() {
                        let resp = handle(&host, &req);
                        let _ = pipe.write_frame(resp.to_string().as_bytes());
                    }
                    pipe.disconnect();
                });
            }
        })
        .ok();
}

pub fn status_json(host: &Host) -> Value {
    let st = host.status().borrow().clone();
    let cfg = host.store().snapshot();
    json!({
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
        "update": super::update::state(),
        "relay": cfg.relay,
        "built_in_relay": glide_core::BUILT_IN_RELAY,
    })
}

fn handle(host: &Host, req: &[u8]) -> Value {
    let v: Value = serde_json::from_slice(req).unwrap_or_default();
    let store = host.store();
    let result = match v["cmd"].as_str() {
        Some("status") => Ok(()),
        Some("set_password") => {
            let pw = v["password"].as_str().unwrap_or("");
            if !pw.is_empty() && pw.trim().chars().count() < 6 {
                return json!({"error": "Use at least 6 characters."});
            }
            store.set_password(pw)
        }
        Some("set_allow_new") => store.update(|c| c.allow_new_devices = v["value"].as_bool().unwrap_or(true)),
        Some("set_auto_update") => store.update(|c| c.auto_update = v["value"].as_bool().unwrap_or(true)),
        Some("forget") => store.forget_device(v["key"].as_str().unwrap_or("")),
        Some("disconnect") => {
            host.disconnect("Disconnected from the PC");
            Ok(())
        }
        Some("set_relay") => {
            let url = v["url"].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return json!({"error": "Relay must be an http(s) URL."});
            }
            let r = store.update(|c| c.relay = url);
            host.reconnect();
            r
        }
        Some("check_update") => {
            super::update::check_soon();
            Ok(())
        }
        _ => return json!({"error": "unknown command"}),
    };
    match result {
        Ok(()) => status_json(host),
        Err(e) => json!({"error": format!("{e:#}")}),
    }
}
