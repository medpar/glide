//! Rendezvous / relay endpoints (Cloudflare Worker + Durable Objects).
//!
//! Both ends dial out over HTTPS (port 443):
//! * the host keeps `/v1/h/{id}/listen` open and is told about incoming sessions,
//! * a client opens `/v1/h/{id}/connect?sid=…`,
//! * the host answers with `/v1/h/{id}/accept?sid=…`; the Durable Object then
//!   joins the two sockets and relays opaque, end-to-end encrypted packets.

use rand::Rng;
use serde::Deserialize;

use crate::crypto::Identity;

#[derive(Clone, Debug)]
pub struct Relay {
    base: String,
}

impl Relay {
    pub fn new(base: &str) -> Relay {
        Relay { base: base.trim_end_matches('/').to_string() }
    }

    pub fn http_base(&self) -> &str {
        &self.base
    }

    fn ws_base(&self) -> String {
        if let Some(rest) = self.base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.base.clone()
        }
    }

    fn signed(&self, id: &Identity, action: &str, host_id: &str, sid: &str) -> String {
        let ts = unix_now();
        let msg = format!("glide|{action}|{host_id}|{sid}|{ts}");
        format!("pk={}&ts={ts}&sig={}", id.sign_public_b64(), id.sign_b64(msg.as_bytes()))
    }

    pub fn connect_url(&self, host_id: &str, sid: &str, client_name: &str) -> String {
        format!(
            "{}/v1/h/{host_id}/connect?sid={sid}&name={}&v={}",
            self.ws_base(),
            urlencode(client_name),
            crate::PROTO_VERSION
        )
    }

    pub fn accept_url(&self, host_id: &str, sid: &str, id: &Identity) -> String {
        format!("{}/v1/h/{host_id}/accept?sid={sid}&{}", self.ws_base(), self.signed(id, "accept", host_id, sid))
    }

    pub fn listen_url(&self, host_id: &str, id: &Identity, host_name: &str) -> String {
        format!(
            "{}/v1/h/{host_id}/listen?name={}&ver={}&{}",
            self.ws_base(),
            urlencode(host_name),
            crate::VERSION,
            self.signed(id, "listen", host_id, "")
        )
    }

    /// Where the host posts its sealed health report: signed with the host's
    /// key over the report's hash, so only that PC can replace it.
    pub fn report_url(&self, host_id: &str, id: &Identity, body: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let hash = crate::crypto::b64(&Sha256::digest(body));
        format!("{}/v1/h/{host_id}/report?{}", self.base, self.signed(id, "report", host_id, &hash))
    }

    pub fn status_url(&self, host_id: &str) -> String {
        format!("{}/v1/h/{host_id}/status", self.base)
    }
}

/// JSON notices sent by the relay as WebSocket text frames.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct Notice {
    pub t: String,
    #[serde(default)]
    pub sid: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

impl Notice {
    pub fn parse(s: &str) -> Option<Notice> {
        serde_json::from_str(s).ok()
    }
}

pub fn new_session_id() -> String {
    let b: [u8; 16] = rand::thread_rng().r#gen();
    crate::crypto::b64(&b)
}

/// AnyDesk-style 9 digit ID (first digit non-zero).
pub fn new_host_id() -> String {
    let mut r = rand::thread_rng();
    let mut s = String::with_capacity(9);
    s.push(char::from(b'1' + r.gen_range(0..9u8)));
    for _ in 0..8 {
        s.push(char::from(b'0' + r.gen_range(0..10u8)));
    }
    s
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let r = Relay::new("https://relay.example.dev/");
        let u = r.connect_url("123456789", "abc", "Alex’s Mac");
        assert!(u.starts_with("wss://relay.example.dev/v1/h/123456789/connect?sid=abc&name=Alex"));
        let id = Identity::generate();
        let a = r.accept_url("123456789", "abc", &id);
        assert!(a.contains("&sig="));
        let h = new_host_id();
        assert_eq!(h.len(), 9);
        assert!(!h.starts_with('0'));
    }
}
