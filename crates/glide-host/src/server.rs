//! Host session side: keeps the relay listen socket, admits clients and
//! bridges each session to a media engine.

use crate::config::ConfigStore;
use crate::engine::{AgentCmd, AgentEvent, Backend, EngineLink};
use glide_core::auth::{Admission, HostAccepted, host_accept};
use glide_core::relay::{Notice, Relay, unix_now};
use glide_core::session::{Incoming, PathKind};
use glide_core::ws::{self, WsIn};
use glide_core::*;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tracing::{info, warn};

#[derive(Clone, Debug, Default, Serialize)]
pub struct HostStatus {
    pub id: String,
    pub online: bool,
    pub error: Option<String>,
    pub session: Option<SessionStatus>,
    /// Open SSH connections.
    pub tunnels: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionStatus {
    pub name: String,
    pub path: String,
    pub since: u64,
}

pub struct Host {
    store: Arc<ConfigStore>,
    backend: Arc<dyn Backend>,
    status: watch::Sender<HostStatus>,
    active: Mutex<Option<(u64, oneshot::Sender<String>)>>,
    next_session: std::sync::atomic::AtomicU64,
    reconnect: tokio::sync::Notify,
    /// Until when viewers are turned away as busy, after someone at the
    /// computer ended a session there: older viewers would reconnect at once.
    held_until: Mutex<Option<std::time::Instant>>,
}

/// How long the computer stays to itself after someone there ends a session:
/// long enough for an older viewer's first attempt to reconnect.
/// The status a host shows until it has a relay.
pub const NO_RELAY: &str = "Enter your relay's address";

const HOLD_AFTER_ENDED_AT_PC: Duration = Duration::from_secs(10);

/// The PC's own admission, turning everyone away while `held`.
struct Admit<'a> {
    store: &'a ConfigStore,
    held: bool,
}

impl Admission for Admit<'_> {
    fn known(&self, client_key: &[u8; 32]) -> Option<String> {
        self.store.known(client_key)
    }
    fn pairing_password(&self) -> Option<String> {
        self.store.pairing_password()
    }
    fn may_attempt(&self) -> bool {
        self.store.may_attempt()
    }
    fn record_failure(&self) {
        self.store.record_failure()
    }
    fn remember(&self, client_key: [u8; 32], name: &str) {
        self.store.remember(client_key, name)
    }
    fn held(&self) -> bool {
        self.held
    }
}

impl Host {
    pub fn new(store: Arc<ConfigStore>, backend: Arc<dyn Backend>) -> Arc<Host> {
        let id = store.snapshot().host_id;
        let (status, _) = watch::channel(HostStatus { id, ..Default::default() });
        Arc::new(Host {
            store,
            backend,
            status,
            active: Mutex::new(None),
            next_session: 1.into(),
            reconnect: tokio::sync::Notify::new(),
            held_until: Mutex::new(None),
        })
    }

    pub fn store(&self) -> &Arc<ConfigStore> {
        &self.store
    }

    pub fn status(&self) -> watch::Receiver<HostStatus> {
        self.status.subscribe()
    }

    /// Reopen the relay listener (after the relay URL changed).
    pub fn reconnect(&self) {
        self.reconnect.notify_one();
    }

    /// End the active session, if any.
    pub fn disconnect(&self, reason: &str) {
        if let Some((_, kick)) = self.active.lock().unwrap().take() {
            let _ = kick.send(reason.to_string());
        }
    }

    /// Keep a listen socket open on the relay forever.
    pub async fn run(self: Arc<Self>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let cfg = self.store.snapshot();
            if !glide_core::is_relay(&cfg.relay) {
                // A build without a relay waits until one is entered.
                self.status.send_modify(|s| {
                    s.online = false;
                    s.error = Some(NO_RELAY.into());
                });
                self.reconnect.notified().await;
                continue;
            }
            let relay = Relay::new(&cfg.relay);
            let url = relay.listen_url(&cfg.host_id, &self.store.identity(), &host_name());
            match ws::connect(&url).await {
                Ok((tx, mut rx)) => {
                    info!("listening on relay as {}", format_id(&cfg.host_id));
                    backoff = Duration::from_secs(1);
                    self.status.send_modify(|s| {
                        s.online = true;
                        s.error = None;
                    });
                    let mut ping = tokio::time::interval(Duration::from_secs(20));
                    let mut last_rx = tokio::time::Instant::now();
                    loop {
                        tokio::select! {
                            m = rx.recv() => {
                                last_rx = tokio::time::Instant::now();
                                match m {
                                    Some(WsIn::Text(t)) => {
                                        if let Some(n) = Notice::parse(&t) {
                                            if n.t == "incoming" {
                                                let sid = n.sid.unwrap_or_default();
                                                let name = n.name.unwrap_or_default();
                                                let ip = n.ip.unwrap_or_default();
                                                info!("incoming session from {name} ({ip})");
                                                tokio::spawn(self.clone().handle_incoming(sid, name));
                                            }
                                        }
                                    }
                                    Some(WsIn::Binary(_)) => {}
                                    Some(WsIn::Closed(r)) => { warn!("listen socket closed: {r}"); break; }
                                    None => break,
                                }
                            }
                            _ = self.reconnect.notified() => {
                                info!("relay settings changed, reconnecting");
                                break;
                            }
                            _ = ping.tick() => {
                                if last_rx.elapsed() > Duration::from_secs(70) {
                                    warn!("listen socket silent, reconnecting");
                                    break;
                                }
                                let _ = tx.try_send_text("ping".into());
                            }
                        }
                    }
                    tx.close().await;
                }
                Err(e) => {
                    warn!("relay listen failed: {e:#}");
                    self.status.send_modify(|s| {
                        s.online = false;
                        s.error = Some(format!("{e:#}"));
                    });
                }
            }
            self.status.send_modify(|s| s.online = false);
            tokio::time::sleep(backoff + Duration::from_millis(rand::random::<u64>() % 500)).await;
            backoff = (backoff * 2).min(Duration::from_secs(20));
        }
    }

    async fn handle_incoming(self: Arc<Self>, sid: String, name: String) {
        let cfg = self.store.snapshot();
        let relay = Relay::new(&cfg.relay);
        let identity = self.store.identity();
        let backend = self.backend.clone();
        let held = self.held_until.lock().unwrap().is_some_and(|t| std::time::Instant::now() < t);
        let admit = Admit { store: &self.store, held };
        let mut acc = match host_accept(&relay, &cfg.host_id, &sid, &identity, &admit, || backend.host_info()).await {
            Ok(acc) => acc,
            Err(e) => {
                warn!("session from {name} not admitted: {e:#}");
                return;
            }
        };
        // The first message says what the Mac wants: a remote desktop
        // (`Start`) or, from 1.1.0, a tunnel.
        match tokio::time::timeout(Duration::from_secs(30), acc.incoming.recv()).await {
            Ok(Some(Incoming::Msg(Msg::OpenTunnel { service }))) => self.run_tunnel(acc, service).await,
            Ok(Some(first)) => self.run_session(acc, first).await,
            Ok(None) => {}
            Err(_) => acc.session.close("Nothing was asked for"),
        }
    }

    async fn run_tunnel(self: Arc<Self>, acc: HostAccepted, service: String) {
        let HostAccepted { session, mut incoming, client } = acc;
        let label = match service.as_str() {
            crate::ssh::SERVICE => "ssh",
            glide_core::files::SERVICE if version_at_least(&client.version, FILES_SINCE) => "files",
            _ => {
                session.send(&Msg::TunnelRefused { reason: format!("This PC doesn't offer {service}.") });
                session.close("Unknown service");
                return;
            }
        };
        let helper = if label == "ssh" { self.backend.spawn_ssh() } else { self.backend.spawn_files() };
        let helper = match helper {
            Ok(h) => h,
            Err(e) => {
                warn!("{label} for {} refused: {e:#}", client.name);
                session.send(&Msg::TunnelRefused { reason: format!("{e:#}") });
                session.close(if label == "ssh" { "SSH unavailable" } else { "Files unavailable" });
                return;
            }
        };
        info!("{label} session started with {} ({} {})", client.name, client.os, client.version);
        session.send(&Msg::TunnelOpened);
        session.start_direct();
        self.status.send_modify(|s| s.tunnels += 1);
        let seed = crate::ssh::host_key_seed(&self.store.identity());
        let reason = crate::ssh::tunnel::run(&session, &mut incoming, helper, seed, label).await;
        self.status.send_modify(|s| s.tunnels = s.tunnels.saturating_sub(1));
        info!("{label} session with {} ended: {reason}", client.name);
        session.close(&reason);
    }

    async fn run_session(self: Arc<Self>, acc: HostAccepted, first: Incoming) {
        let HostAccepted { session, mut incoming, client } = acc;
        let mut first = Some(first);
        let n = self.next_session.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (kick_tx, mut kick_rx) = oneshot::channel::<String>();
        if let Some((_, old)) = self.active.lock().unwrap().replace((n, kick_tx)) {
            let _ = old.send("Another device connected".into());
        }
        info!("session started with {} ({} {})", client.name, client.os, client.version);
        self.status.send_modify(|s| {
            s.session = Some(SessionStatus { name: client.name.clone(), path: "relay".into(), since: unix_now() })
        });
        session.start_direct();

        let mut link: Option<EngineLink> = None;
        let mut start: Option<StartParams> = None;
        let mut stream_cfg: Option<(Option<(u32, u32)>, u32, u8, bool)> = None;
        let client_ten_bit = version_at_least(&client.version, TEN_BIT_SINCE);
        let client_devices = version_at_least(&client.version, DEVICES_SINCE);
        if version_at_least(&client.version, WAKE_SINCE) {
            // What the Mac needs to wake this PC later; looked up off the async threads.
            let s = session.clone();
            tokio::task::spawn_blocking(move || {
                let adapters = crate::wake::adapters();
                if !adapters.is_empty() {
                    s.send(&Msg::WakeInfo { adapters });
                }
            });
        }
        // The Mac's microphone and camera, as last offered; sent again to a reopened engine.
        let mut offer: Option<(bool, bool)> = None;
        // Reorders out-of-order QUIC uni-stream camera frames before OpenH264.
        let mut cam_order = CameraOrder::default();
        let mut last_cam_key_req = tokio::time::Instant::now() - Duration::from_secs(5);
        // Extra Mac screens, sent again to an engine that restarts.
        let mut extra_displays: Vec<DisplaySpec> = Vec::new();
        let mut reopen_at: Option<tokio::time::Instant> = None;
        let mut direct = false;
        let reason = loop {
            let ev = async {
                match link.as_mut() {
                    Some(l) => l.events.recv().await,
                    None => std::future::pending().await,
                }
            };
            let reopen = async {
                match reopen_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            };
            let cam_gap_deadline = async {
                match cam_order.deadline(Duration::from_millis(120)) {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                r = &mut kick_rx => {
                    break r.unwrap_or_else(|_| "Disconnected".into());
                }
                inc = async { match first.take() { Some(i) => Some(i), None => incoming.recv().await } } => match inc {
                    Some(Incoming::Msg(m)) => {
                        let cmd = match m {
                            Msg::Input(e) => Some(AgentCmd::Input(e)),
                            Msg::FrameAck { id } => Some(AgentCmd::Ack { id, at_us: now_us() }),
                            Msg::Ping { t_us } => {
                                session.send_dgram(&Msg::Pong { t_us, host_us: now_us() });
                                None
                            }
                            Msg::ConfigureStream { resolution, scale_percent, max_fps, full_range } => {
                                stream_cfg = Some((resolution, scale_percent, max_fps, full_range));
                                if let Some(s) = &mut start {
                                    if resolution.is_some() {
                                        s.resolution = resolution;
                                    }
                                    if max_fps > 0 {
                                        s.max_fps = max_fps;
                                    }
                                }
                                Some(AgentCmd::ConfigureStream { resolution, scale_percent, max_fps, full_range })
                            }
                            Msg::Start(p) => {
                                start = Some(p.clone());
                                if link.is_none() {
                                    match self.backend.open() {
                                        Ok(l) => link = Some(l),
                                        Err(e) => {
                                            warn!("engine failed to start: {e:#}");
                                            reopen_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                                        }
                                    }
                                }
                                if let Some(l) = &link {
                                    l.cmd.send(AgentCmd::SetPath(direct));
                                    l.cmd.send(AgentCmd::SetCapabilities { ten_bit: client_ten_bit });
                                    if let Some((resolution, scale_percent, max_fps, full_range)) = stream_cfg {
                                        l.cmd.send(AgentCmd::ConfigureStream { resolution, scale_percent, max_fps, full_range });
                                    }
                                    if let Some((mic, camera)) = offer {
                                        l.cmd.send(AgentCmd::OfferDevices { mic, camera });
                                    }
                                    if !extra_displays.is_empty() {
                                        l.cmd.send(AgentCmd::ExtraDisplays(extra_displays.clone()));
                                    }
                                }
                                Some(AgentCmd::Start(p))
                            }
                            Msg::RequestKeyframe => Some(AgentCmd::RequestKeyframe),
                            Msg::SelectDisplay { id } => {
                                if let Some(s) = &mut start { s.display = Some(id); }
                                Some(AgentCmd::SelectDisplay(id))
                            }
                            Msg::SetResolution { id, width, height } => Some(AgentCmd::SetResolution { id, width, height }),
                            Msg::RestoreResolution { id } => Some(AgentCmd::RestoreResolution { id }),
                            Msg::Clipboard { items } => Some(AgentCmd::Clipboard(items)),
                            Msg::SetClipboardMode { mode } => {
                                if let Some(s) = &mut start { s.clipboard = mode; }
                                Some(AgentCmd::SetClipboardMode(mode))
                            }
                            Msg::SetAudio { sound } => {
                                if let Some(s) = &mut start { s.sound = sound; }
                                Some(AgentCmd::SetAudio(sound))
                            }
                            Msg::SetMaxBitrate { kbps } => Some(AgentCmd::SetMaxBitrate(kbps)),
                            Msg::Unlock { secret } => Some(AgentCmd::Unlock(secret)),
                            Msg::SecureAttention => Some(AgentCmd::SecureAttention),
                            Msg::OfferDevices { mic, camera } => {
                                info!("Mac offers microphone {mic}, camera {camera}");
                                offer = Some((mic, camera));
                                Some(AgentCmd::OfferDevices { mic, camera })
                            }
                            Msg::ConfigureExtraDisplays { displays } => {
                                info!("Mac asks for {} extra display(s)", displays.len());
                                extra_displays = displays.clone();
                                Some(AgentCmd::ExtraDisplays(displays))
                            }
                            Msg::InputOn { display, event } => Some(AgentCmd::InputOn { display, event }),
                            Msg::DisplayFrameAck { display, id } => Some(AgentCmd::DisplayAck { display, id }),
                            Msg::DisplayKeyframe { display } => Some(AgentCmd::DisplayKeyframe(display)),
                            Msg::Bye { reason } => break format!("Client left: {reason}"),
                            _ => None,
                        };
                        if let (Some(cmd), Some(l)) = (cmd, &link) {
                            l.cmd.send(cmd);
                        }
                    }
                    Some(Incoming::Path(p)) => {
                        direct = p != PathKind::Relay;
                        info!("path is now {p:?}");
                        cam_order.resync();
                        if client_devices && offer.is_some_and(|(_, cam)| cam) {
                            last_cam_key_req = tokio::time::Instant::now();
                            session.send(&Msg::CameraKeyframe);
                        }
                        if let Some(l) = &link {
                            l.cmd.send(AgentCmd::SetPath(direct));
                            l.cmd.send(AgentCmd::RequestKeyframe);
                        }
                        let name = match p { PathKind::Relay => "relay", PathKind::Direct => "direct", PathKind::DirectLan => "lan" };
                        self.status.send_modify(|s| if let Some(ss) = &mut s.session { ss.path = name.into(); });
                    }
                    Some(Incoming::Mic(h, data)) => {
                        if let Some(l) = &link {
                            l.cmd.send(AgentCmd::Mic { seq: h.seq, data: data.to_vec() });
                        }
                    }
                    Some(Incoming::Camera(h, data)) => {
                        let now = tokio::time::Instant::now();
                        for (key, frame) in cam_order.push(h.frame_id, h.is_keyframe(), data, now) {
                            if let Some(l) = &link {
                                l.cmd.send(AgentCmd::Camera { key, data: frame.to_vec() });
                            }
                        }
                        if cam_order.need_key && client_devices && last_cam_key_req.elapsed() > Duration::from_millis(300) {
                            last_cam_key_req = now;
                            session.send(&Msg::CameraKeyframe);
                        }
                    }
                    Some(Incoming::Video(..)) | Some(Incoming::Audio(..)) | Some(Incoming::DisplayVideo(..)) => {}
                    Some(Incoming::Closed(r)) => break r,
                    None => break "Connection closed".into(),
                },
                ev = ev => match ev {
                    Some(AgentEvent::Video { header, data }) => {
                        if let Ok((h, _)) = VideoHeader::read(&header) {
                            if !session.send_video(&h, &data) {
                                if let Some(l) = &link { l.cmd.send(AgentCmd::RequestKeyframe); }
                            }
                        }
                    }
                    Some(AgentEvent::Audio { seq, data }) => session.send_audio(&AudioHeader { seq }, &data),
                    Some(AgentEvent::Cursor { id, visible, shape }) => session.send(&Msg::Cursor { id, visible, shape }),
                    Some(AgentEvent::Clipboard(items)) => session.send(&Msg::Clipboard { items }),
                    Some(AgentEvent::HostInfo(h)) => session.send(&Msg::HostInfo(h)),
                    Some(AgentEvent::Stats(s)) => session.send_dgram(&Msg::Stats(s)),
                    Some(AgentEvent::Devices { mic, camera, camera_format }) => {
                        if client_devices {
                            info!("devices: microphone {mic:?}, camera {camera:?} {camera_format:?}");
                            session.send(&Msg::Devices { mic, camera, camera_format });
                        }
                    }
                    Some(AgentEvent::CameraKeyframe) => {
                        if client_devices {
                            session.send(&Msg::CameraKeyframe);
                        }
                    }
                    Some(AgentEvent::DisplayVideo { display, header, data }) => {
                        if let Ok((h, _)) = VideoHeader::read(&header) {
                            if !session.send_display_video(display, &h, &data) {
                                if let Some(l) = &link { l.cmd.send(AgentCmd::DisplayKeyframe(display)); }
                            }
                        }
                    }
                    Some(AgentEvent::EndedAtPc) => {
                        info!("Ctrl pressed three times at the PC: ending the session");
                        *self.held_until.lock().unwrap() = Some(std::time::Instant::now() + HOLD_AFTER_ENDED_AT_PC);
                        break glide_core::auth::ENDED_AT_PC.to_string();
                    }
                    Some(AgentEvent::Exited(why)) => {
                        warn!("engine exited: {why}");
                        link = None;
                        reopen_at = Some(tokio::time::Instant::now() + Duration::from_millis(400));
                    }
                    None => {
                        warn!("engine channel closed");
                        link = None;
                        reopen_at = Some(tokio::time::Instant::now() + Duration::from_millis(400));
                    }
                },
                _ = cam_gap_deadline => {
                    cam_order.give_up();
                    if client_devices && last_cam_key_req.elapsed() > Duration::from_millis(300) {
                        last_cam_key_req = tokio::time::Instant::now();
                        session.send(&Msg::CameraKeyframe);
                    }
                }
                _ = reopen => {
                    reopen_at = None;
                    if let Some(p) = start.clone() {
                        match self.backend.open() {
                            Ok(l) => {
                                l.cmd.send(AgentCmd::SetPath(direct));
                                l.cmd.send(AgentCmd::SetCapabilities { ten_bit: client_ten_bit });
                                if let Some((resolution, scale_percent, max_fps, full_range)) = stream_cfg {
                                    l.cmd.send(AgentCmd::ConfigureStream { resolution, scale_percent, max_fps, full_range });
                                }
                                l.cmd.send(AgentCmd::Start(p));
                                if let Some((mic, camera)) = offer {
                                    l.cmd.send(AgentCmd::OfferDevices { mic, camera });
                                }
                                if !extra_displays.is_empty() {
                                    l.cmd.send(AgentCmd::ExtraDisplays(extra_displays.clone()));
                                }
                                link = Some(l);
                                session.send(&Msg::HostInfo(self.backend.host_info()));
                            }
                            Err(e) => {
                                warn!("engine restart failed: {e:#}");
                                reopen_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                            }
                        }
                    }
                }
            }
        };
        info!("session with {} ended: {reason}", client.name);
        if let Some(l) = &link {
            l.cmd.send(AgentCmd::Shutdown);
        }
        self.backend.session_ended();
        session.close(&reason);
        let mut active = self.active.lock().unwrap();
        // Unless a newer session took its place. `disconnect` empties
        // `active` before kicking this one, and the status must still clear:
        // a session that seems open holds back updates.
        if !active.as_ref().is_some_and(|(id, _)| *id != n) {
            *active = None;
            self.status.send_modify(|s| s.session = None);
        }
    }
}

pub fn host_name() -> String {
    #[cfg(windows)]
    {
        if let Ok(n) = std::env::var("COMPUTERNAME") {
            return n;
        }
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().trim_end_matches(".local").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "PC".into())
}

/// Puts incoming Mac camera frames back in sending order before OpenH264.
/// Each camera frame travels on its own QUIC unidirectional stream, so frame
/// N+1 can finish ahead of frame N; holding briefly avoids reference-frame
/// corruption and unnecessary keyframe stalls.
#[derive(Default)]
struct CameraOrder {
    next: Option<u32>,
    held: std::collections::BTreeMap<u32, (bool, bytes::Bytes)>,
    waiting_since: Option<tokio::time::Instant>,
    need_key: bool,
}

impl CameraOrder {
    fn push(&mut self, id: u32, key: bool, data: bytes::Bytes, now: tokio::time::Instant) -> Vec<(bool, bytes::Bytes)> {
        let behind = |n: u32| (n.wrapping_sub(id) as i32) > 0;
        let mut out = Vec::new();
        if key {
            if self.next.is_some_and(behind) && !self.need_key {
                return out;
            }
            self.need_key = false;
            self.held.retain(|&k, _| (k.wrapping_sub(id) as i32) > 0);
            self.next = Some(id.wrapping_add(1));
            out.push((true, data));
        } else if self.need_key {
            return out;
        } else {
            match self.next {
                None => {
                    self.next = Some(id.wrapping_add(1));
                    out.push((false, data));
                }
                Some(n) if n == id => {
                    self.next = Some(id.wrapping_add(1));
                    out.push((false, data));
                }
                Some(n) if behind(n) => return out,
                Some(_) => {
                    self.held.insert(id, (false, data));
                    self.waiting_since.get_or_insert(now);
                    if self.held.len() > 16 {
                        self.give_up();
                    }
                    return out;
                }
            }
        }
        while let Some(n) = self.next {
            match self.held.remove(&n) {
                Some(f) => {
                    out.push(f);
                    self.next = Some(n.wrapping_add(1));
                }
                None => break,
            }
        }
        self.waiting_since = if self.held.is_empty() { None } else { Some(now) };
        out
    }

    fn deadline(&self, wait: Duration) -> Option<tokio::time::Instant> {
        self.waiting_since.map(|t| t + wait)
    }

    fn give_up(&mut self) {
        self.held.clear();
        self.waiting_since = None;
        self.need_key = true;
    }

    fn resync(&mut self) {
        self.held.clear();
        self.waiting_since = None;
        self.next = None;
        self.need_key = true;
    }
}

#[cfg(test)]
mod camera_order_tests {
    use super::*;

    #[test]
    fn reorders_out_of_order_camera_frames() {
        let now = tokio::time::Instant::now();
        let mut o = CameraOrder::default();
        let out = o.push(0, true, bytes::Bytes::from_static(b"k0"), now);
        assert_eq!(out.len(), 1);
        // Frame 2 arrives before frame 1 on QUIC uni-streams.
        assert!(o.push(2, false, bytes::Bytes::from_static(b"p2"), now).is_empty());
        assert!(o.deadline(Duration::from_millis(120)).is_some());
        let out = o.push(1, false, bytes::Bytes::from_static(b"p1"), now);
        let tags: Vec<&[u8]> = out.iter().map(|(_, b)| b.as_ref()).collect();
        assert_eq!(tags, vec![b"p1".as_slice(), b"p2".as_slice()]);
        assert!(!o.need_key);
    }

    #[test]
    fn keyframe_recovers_after_loss() {
        let now = tokio::time::Instant::now();
        let mut o = CameraOrder::default();
        o.push(0, true, bytes::Bytes::from_static(b"k0"), now);
        o.push(2, false, bytes::Bytes::from_static(b"p2"), now);
        o.give_up();
        assert!(o.need_key);
        assert!(o.push(3, false, bytes::Bytes::from_static(b"p3"), now).is_empty());
        let out = o.push(4, true, bytes::Bytes::from_static(b"k4"), now);
        assert_eq!(out.len(), 1);
        assert!(out[0].0);
        assert!(!o.need_key);
    }
}
