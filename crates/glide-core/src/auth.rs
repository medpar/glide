//! Connection setup on top of the relay: rendezvous, Noise handshake, then
//! either "known device" admission or first-time pairing with the PC password
//! (SPAKE2, bound to the handshake so a malicious relay cannot sit in between).

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::sync::mpsc;
use tracing::info;

use crate::crypto::{Identity, pair_finish, pair_mac, pair_start, pair_verify};
use crate::proto::{DenyReason, HostInfo, Msg, PROTO_VERSION, PairReason};
use crate::relay::{Notice, Relay, new_session_id};
use crate::session::{Incoming, Role, Session};
use crate::ws::{self, WsIn, WsReceiver, WsSender};

/// User-facing connection errors.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("The PC is offline or Glide is not running on it.")]
    Offline,
    #[error("The PC did not answer in time.")]
    Timeout,
    #[error("The PC is busy with another connection.")]
    Busy,
    #[error("The password is incorrect.")]
    WrongPassword,
    #[error("Too many attempts. Try again in a few minutes.")]
    TooManyAttempts,
    #[error("This PC does not accept new devices right now.")]
    PairingDisabled,
    #[error("The PC's identity has changed. Remove it and add it again if you reinstalled Glide on it.")]
    HostKeyMismatch,
    #[error("Glide on the PC needs to be updated.")]
    Incompatible,
    #[error("Connection cancelled.")]
    Cancelled,
    #[error("Can't reach the Glide relay. Check your internet connection.")]
    RelayUnreachable,
    #[error("{}", ENDED_AT_PC)]
    EndedAtPc,
    #[error("Enter your relay's address in Glide's settings.")]
    NoRelay,
}

/// Why a host ends a session when someone at the computer pressed Ctrl three
/// times. Viewers from `ENDED_AT_PC_SINCE` don't reconnect; older ones show it
/// as a lost connection, and the host turns them away as busy for a moment.
pub const ENDED_AT_PC: &str = "Someone at the PC ended the session.";
pub const ENDED_AT_PC_SINCE: &str = "1.4.0";

async fn wait_ready(rx: &mut WsReceiver, timeout: Duration) -> Result<()> {
    let r = tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Some(WsIn::Text(t)) => {
                    if let Some(n) = Notice::parse(&t) {
                        match n.t.as_str() {
                            "ready" => return Ok(()),
                            "error" => {
                                return Err(match n.code.as_deref() {
                                    Some("offline") => ConnectError::Offline.into(),
                                    Some("busy") => ConnectError::Busy.into(),
                                    Some("timeout") => ConnectError::Timeout.into(),
                                    _ => anyhow!(n.message.unwrap_or_else(|| "relay error".into())),
                                });
                            }
                            _ => {}
                        }
                    }
                }
                Some(WsIn::Binary(_)) => {}
                Some(WsIn::Closed(_)) | None => return Err(ConnectError::Offline.into()),
            }
        }
    })
    .await;
    r.unwrap_or_else(|_| Err(ConnectError::Timeout.into()))
}

/// Everything the client needs to open a session.
pub struct ClientParams {
    pub relay: Relay,
    pub host_id: String,
    pub identity: Identity,
    pub name: String,
    pub os: String,
    /// Host key from a previous pairing; enforced when present.
    pub pinned_host_key: Option<[u8; 32]>,
    /// Password to use if the PC asks for pairing.
    pub password: Option<String>,
}

pub enum ClientStatus {
    ReachingPc,
    Securing,
    NeedPassword { wrong: bool },
    Pairing,
}

pub struct ClientConnected {
    pub session: Session,
    pub incoming: mpsc::UnboundedReceiver<Incoming>,
    pub host: HostInfo,
    pub host_key: [u8; 32],
    pub paired_now: bool,
}

/// Connect to a host. `passwords` delivers passwords typed by the user after a
/// `NeedPassword` status (an empty string cancels).
pub async fn client_connect(
    p: ClientParams,
    mut passwords: mpsc::UnboundedReceiver<String>,
    status: impl Fn(ClientStatus) + Send,
) -> Result<ClientConnected> {
    status(ClientStatus::ReachingPc);
    let sid = new_session_id();
    let url = p.relay.connect_url(&p.host_id, &sid, &p.name);
    let (tx, mut rx): (WsSender, WsReceiver) = ws::connect(&url).await.map_err(|e| {
        info!("relay connect failed: {e:#}");
        anyhow::Error::from(ConnectError::RelayUnreachable)
    })?;
    wait_ready(&mut rx, Duration::from_secs(20)).await?;
    status(ClientStatus::Securing);
    let (session, mut incoming) = Session::establish(Role::Client, &p.identity, &sid, tx, rx).await?;

    if let Some(pin) = p.pinned_host_key {
        if pin != session.remote_static() {
            session.close("host key mismatch");
            bail!(ConnectError::HostKeyMismatch);
        }
    }
    session.send(&Msg::Hello { proto: PROTO_VERSION, version: crate::VERSION.into(), name: p.name.clone(), os: p.os.clone() });

    let hash = session.handshake_hash();
    let mut password = p.password.clone();
    let mut paired_now = false;
    let mut wrong = false;
    loop {
        let m = next_msg(&mut incoming, Duration::from_secs(30)).await?;
        match m {
            Msg::Welcome { host, paired_now: p2 } => {
                return Ok(ClientConnected {
                    host_key: session.remote_static(),
                    session,
                    incoming,
                    host,
                    paired_now: paired_now || p2,
                });
            }
            Msg::PairingRequired { reason: PairReason::Unknown } => {
                let pw = match password.take().filter(|s| !s.is_empty() && !wrong) {
                    Some(pw) => pw,
                    None => {
                        status(ClientStatus::NeedPassword { wrong });
                        let pw = passwords.recv().await.unwrap_or_default();
                        if pw.is_empty() {
                            session.close("cancelled");
                            bail!(ConnectError::Cancelled);
                        }
                        pw
                    }
                };
                status(ClientStatus::Pairing);
                let (state, out) = pair_start(&pw);
                session.send(&Msg::PairStart { spake: out });
                let reply = loop {
                    match next_msg(&mut incoming, Duration::from_secs(20)).await? {
                        Msg::PairReply { spake } => break spake,
                        Msg::Denied { reason } => bail!(deny_error(reason)),
                        _ => {}
                    }
                };
                let key = pair_finish(state, &reply)?;
                session.send(&Msg::PairConfirm { mac: pair_mac(&key, b"client", &hash) });
                loop {
                    match next_msg(&mut incoming, Duration::from_secs(20)).await? {
                        Msg::PairConfirm { mac } => {
                            if !pair_verify(&key, b"host", &hash, &mac) {
                                session.close("pairing verification failed");
                                bail!("The PC could not prove its identity.");
                            }
                            paired_now = true;
                            break;
                        }
                        Msg::Denied { reason: DenyReason::WrongPassword } => {
                            wrong = true;
                            break;
                        }
                        Msg::Denied { reason } => bail!(deny_error(reason)),
                        _ => {}
                    }
                }
            }
            Msg::Denied { reason } => bail!(deny_error(reason)),
            _ => {}
        }
    }
}

fn deny_error(r: DenyReason) -> ConnectError {
    match r {
        DenyReason::WrongPassword => ConnectError::WrongPassword,
        DenyReason::TooManyAttempts => ConnectError::TooManyAttempts,
        DenyReason::PairingDisabled => ConnectError::PairingDisabled,
        DenyReason::Incompatible => ConnectError::Incompatible,
        DenyReason::Busy => ConnectError::Busy,
    }
}

async fn next_msg(rx: &mut mpsc::UnboundedReceiver<Incoming>, timeout: Duration) -> Result<Msg> {
    let r = tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Some(Incoming::Msg(m)) => return Ok(m),
                Some(Incoming::Closed(r)) if r == ENDED_AT_PC => return Err(ConnectError::EndedAtPc.into()),
                Some(Incoming::Closed(r)) => return Err(anyhow!(r)),
                None => return Err(anyhow!("session ended")),
                _ => {}
            }
        }
    })
    .await;
    r.unwrap_or_else(|_| Err(ConnectError::Timeout.into()))
}

/// Host-side admission policy and pairing secret.
pub trait Admission: Send + Sync {
    /// Name of the device if this client key is already paired.
    fn known(&self, client_key: &[u8; 32]) -> Option<String>;
    /// The PC password used for pairing, if pairing is enabled.
    fn pairing_password(&self) -> Option<String>;
    /// Rate limiter for failed attempts.
    fn may_attempt(&self) -> bool;
    fn record_failure(&self);
    fn remember(&self, client_key: [u8; 32], name: &str);
    /// Someone at the computer ended a session there moments ago: turn
    /// viewers away for now.
    fn held(&self) -> bool {
        false
    }
}

pub struct ClientInfo {
    pub name: String,
    pub os: String,
    pub version: String,
    pub key: [u8; 32],
    pub paired_now: bool,
}

pub struct HostAccepted {
    pub session: Session,
    pub incoming: mpsc::UnboundedReceiver<Incoming>,
    pub client: ClientInfo,
}

/// Accept an incoming session announced on the listen socket.
pub async fn host_accept(
    relay: &Relay,
    host_id: &str,
    sid: &str,
    identity: &Identity,
    admission: &dyn Admission,
    host_info: impl Fn() -> HostInfo,
) -> Result<HostAccepted> {
    let url = relay.accept_url(host_id, sid, identity);
    let (tx, mut rx) = ws::connect(&url).await?;
    wait_ready(&mut rx, Duration::from_secs(15)).await?;
    let (session, mut incoming) = Session::establish(Role::Host, identity, sid, tx, rx).await?;
    let key = session.remote_static();
    let hash = session.handshake_hash();

    let (name, os, version) = loop {
        match next_msg(&mut incoming, Duration::from_secs(15)).await? {
            Msg::Hello { proto, version, name, os } => {
                if proto != PROTO_VERSION {
                    session.send(&Msg::Denied { reason: DenyReason::Incompatible });
                    bail!("client speaks protocol {proto}");
                }
                break (name, os, version);
            }
            _ => {}
        }
    };

    if admission.held() {
        if crate::version_at_least(&version, ENDED_AT_PC_SINCE) {
            session.close(ENDED_AT_PC);
        } else {
            // Older viewers retry a lost connection, but not a busy PC.
            session.send(&Msg::Denied { reason: DenyReason::Busy });
            session.close("busy");
        }
        bail!("turned away for now: someone at the PC ended a session");
    }

    if let Some(known_name) = admission.known(&key) {
        info!("known device connected: {known_name}");
        session.send(&Msg::Welcome { host: host_info(), paired_now: false });
        return Ok(HostAccepted { session, incoming, client: ClientInfo { name, os, version, key, paired_now: false } });
    }

    let Some(password) = admission.pairing_password() else {
        session.send(&Msg::Denied { reason: DenyReason::PairingDisabled });
        session.close("pairing disabled");
        bail!("pairing disabled");
    };
    session.send(&Msg::PairingRequired { reason: PairReason::Unknown });

    for _attempt in 0..5 {
        let spake = loop {
            match next_msg(&mut incoming, Duration::from_secs(300)).await? {
                Msg::PairStart { spake } => break spake,
                _ => {}
            }
        };
        if !admission.may_attempt() {
            session.send(&Msg::Denied { reason: DenyReason::TooManyAttempts });
            session.close("too many attempts");
            bail!("too many pairing attempts");
        }
        let (state, out) = pair_start(&password);
        session.send(&Msg::PairReply { spake: out });
        let key_ab = pair_finish(state, &spake)?;
        let mac = loop {
            match next_msg(&mut incoming, Duration::from_secs(20)).await? {
                Msg::PairConfirm { mac } => break mac,
                _ => {}
            }
        };
        if pair_verify(&key_ab, b"client", &hash, &mac) {
            admission.remember(key, &name);
            session.send(&Msg::PairConfirm { mac: pair_mac(&key_ab, b"host", &hash) });
            session.send(&Msg::Welcome { host: host_info(), paired_now: true });
            info!("paired new device: {name}");
            return Ok(HostAccepted { session, incoming, client: ClientInfo { name, os, version, key, paired_now: true } });
        }
        admission.record_failure();
        session.send(&Msg::Denied { reason: DenyReason::WrongPassword });
        session.send(&Msg::PairingRequired { reason: PairReason::Unknown });
    }
    session.close("too many attempts");
    bail!("too many pairing attempts")
}
