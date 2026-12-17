//! A client session: connect (pairing if needed), start the stream, keep the
//! clock/RTT estimate, acknowledge frames and surface everything as events.

use anyhow::Result;
use bytes::Bytes;
use glide_core::auth::{ClientParams, ClientStatus, ConnectError, client_connect};
use glide_core::crypto::{Identity, b64, unb64};
use glide_core::relay::Relay;
use glide_core::session::{Incoming, PathKind, Session};
use glide_core::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ConnectConfig {
    pub relay: String,
    pub host_id: String,
    pub identity: String,
    pub name: String,
    pub os: String,
    pub pinned_host_key: Option<String>,
    pub password: Option<String>,
    pub display: Option<u32>,
    pub max_fps: u8,
    pub codecs: Vec<Codec>,
    pub sound: SoundMode,
    pub clipboard: ClipboardMode,
    pub max_bitrate_kbps: u32,
    pub resolution: Option<(u32, u32)>,
    /// Desired Windows DPI scale in percent (e.g. 100, 200); 0 = 100%.
    pub scale_percent: u32,
    /// Whether this client renders full-range BT.709 video (`video_flags::FULL_RANGE`).
    pub full_range: bool,
    pub direct: bool,
}

impl Default for ConnectConfig {
    fn default() -> Self {
        ConnectConfig {
            relay: glide_core::default_relay(),
            host_id: String::new(),
            identity: String::new(),
            name: "Mac".into(),
            os: "macOS".into(),
            pinned_host_key: None,
            password: None,
            display: None,
            max_fps: 60,
            codecs: vec![Codec::H264],
            sound: SoundMode::OnThisMac,
            clipboard: ClipboardMode::Bidirectional,
            max_bitrate_kbps: 0,
            resolution: None,
            scale_percent: 0,
            full_range: false,
            direct: true,
        }
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ClientStats {
    pub path: String,
    pub rtt_ms: f32,
    pub latency_ms: f32,
    pub fps: f32,
    pub kbps: u32,
    pub host: Option<HostStats>,
}

pub enum Event {
    Status { stage: &'static str, wrong: bool },
    Connected { host: HostInfo, host_key: String, paired_now: bool },
    HostInfo(HostInfo),
    Video { header: VideoHeader, data: Bytes, latency_us: i64 },
    Audio { seq: u32, data: Bytes },
    Cursor { id: u64, visible: bool, shape: Option<CursorShape> },
    Clipboard(Vec<ClipItem>),
    Path(PathKind),
    Stats(ClientStats),
    Disconnected { code: &'static str, message: Option<String> },
    /// The PC's use of the Mac's microphone and camera (1.3.0).
    Devices { mic: DeviceState, camera: DeviceState, camera_format: Option<CameraFormat> },
    /// The PC needs a camera keyframe.
    CameraKeyframe,
    /// Network adapters that can wake the PC.
    WakeInfo(Vec<WakeAdapter>),
    /// A frame of extra display `display` (1, 2…), in order.
    DisplayVideo { display: u8, header: VideoHeader, data: Bytes },
}

pub enum Cmd {
    Password(String),
    Input(InputEvent),
    /// Unreliable, latest-wins (pointer motion).
    InputLossy(InputEvent),
    Msg(Msg),
    /// One Opus packet of the Mac's microphone.
    Mic { seq: u32, data: Vec<u8> },
    /// One H.264 frame (Annex B) of the Mac's camera.
    Camera { header: VideoHeader, data: Vec<u8> },
    /// Input on extra display `display` (1, 2…); `lossy` for pointer motion.
    InputOn { display: u8, event: InputEvent, lossy: bool },
    Disconnect,
}

#[derive(Clone)]
pub struct Handle {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

pub fn spawn(rt: &tokio::runtime::Handle, cfg: ConnectConfig, events: Arc<dyn Fn(Event) + Send + Sync>) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    rt.spawn(async move {
        let ev = events.clone();
        let (code, message) = match run(cfg, rx, events).await {
            Ok(()) => ("closed", None),
            Err(e) => (error_code(&e), Some(e.to_string())),
        };
        ev(Event::Disconnected { code, message });
    });
    Handle { tx }
}

/// A handle whose session never started (bad configuration).
pub fn spawn_dead() -> Handle {
    let (tx, _rx) = mpsc::unbounded_channel();
    Handle { tx }
}

fn error_code(e: &anyhow::Error) -> &'static str {
    match e.downcast_ref::<ConnectError>() {
        Some(ConnectError::Offline) => "offline",
        Some(ConnectError::Timeout) => "timeout",
        Some(ConnectError::Busy) => "busy",
        Some(ConnectError::WrongPassword) => "wrong_password",
        Some(ConnectError::TooManyAttempts) => "too_many_attempts",
        Some(ConnectError::PairingDisabled) => "pairing_disabled",
        Some(ConnectError::HostKeyMismatch) => "host_key_mismatch",
        Some(ConnectError::Incompatible) => "incompatible",
        Some(ConnectError::Cancelled) => "cancelled",
        Some(ConnectError::RelayUnreachable) => "relay_unreachable",
        Some(ConnectError::EndedAtPc) => "ended_at_pc",
        Some(ConnectError::NoRelay) => "no_relay",
        None => "lost",
    }
}

async fn run(cfg: ConnectConfig, mut cmds: mpsc::UnboundedReceiver<Cmd>, ev: Arc<dyn Fn(Event) + Send + Sync>) -> Result<()> {
    glide_core::install_crypto_provider();
    if !glide_core::is_relay(&cfg.relay) {
        return Err(ConnectError::NoRelay.into());
    }
    let identity = Identity::from_bytes(&unb64(&cfg.identity)?)?;
    let pinned = match &cfg.pinned_host_key {
        Some(k) if !k.is_empty() => {
            let v = unb64(k)?;
            Some(<[u8; 32]>::try_from(v.as_slice()).map_err(|_| anyhow::anyhow!("bad pinned key"))?)
        }
        _ => None,
    };
    let params = ClientParams {
        relay: Relay::new(&cfg.relay),
        host_id: normalize_id(&cfg.host_id).ok_or_else(|| anyhow::anyhow!("Enter the 9-digit ID shown on the PC."))?,
        identity,
        name: cfg.name.clone(),
        os: cfg.os.clone(),
        pinned_host_key: pinned,
        password: cfg.password.clone().filter(|p| !p.is_empty()),
    };

    // Passwords typed while connecting go to the handshake; everything else waits.
    let (pw_tx, pw_rx) = mpsc::unbounded_channel();
    let ev2 = ev.clone();
    let connect = client_connect(params, pw_rx, move |s| {
        let (stage, wrong) = match s {
            ClientStatus::ReachingPc => ("reaching", false),
            ClientStatus::Securing => ("securing", false),
            ClientStatus::NeedPassword { wrong } => ("need_password", wrong),
            ClientStatus::Pairing => ("pairing", false),
        };
        ev2(Event::Status { stage, wrong });
    });
    tokio::pin!(connect);
    let connected = loop {
        tokio::select! {
            r = &mut connect => break r?,
            c = cmds.recv() => match c {
                Some(Cmd::Password(p)) => { let _ = pw_tx.send(p); }
                Some(Cmd::Disconnect) | None => return Err(ConnectError::Cancelled.into()),
                Some(_) => {}
            }
        }
    };
    let session = connected.session;
    let mut incoming = connected.incoming;
    let host_supports_configure = version_at_least(&connected.host.version, CONFIGURE_SINCE);
    let host_devices = version_at_least(&connected.host.version, DEVICES_SINCE);
    let host_displays = version_at_least(&connected.host.version, DISPLAYS_SINCE);
    ev(Event::Connected { host: connected.host, host_key: b64(&connected.host_key), paired_now: connected.paired_now });
    info!("connected; starting stream");

    // For PCs < 1.2.0, fall back to logical (1x) dimensions and skip ConfigureStream.
    let start_resolution = if !host_supports_configure && cfg.scale_percent > 100 {
        cfg.resolution.map(|(w, h)| {
            let s = (cfg.scale_percent as f64 / 100.0).max(1.0);
            (((w as f64 / s).round() as u32 + 1) & !1, ((h as f64 / s).round() as u32 + 1) & !1)
        })
    } else {
        cfg.resolution
    };
    if host_supports_configure && (cfg.scale_percent > 0 || cfg.full_range) {
        session.send(&Msg::ConfigureStream {
            resolution: cfg.resolution,
            scale_percent: cfg.scale_percent,
            max_fps: cfg.max_fps,
            full_range: cfg.full_range,
        });
    }
    session.send(&Msg::Start(StartParams {
        display: cfg.display,
        max_fps: cfg.max_fps,
        codecs: cfg.codecs.clone(),
        sound: cfg.sound,
        clipboard: cfg.clipboard,
        max_bitrate_kbps: cfg.max_bitrate_kbps,
        resolution: start_resolution,
    }));
    if cfg.direct {
        session.start_direct();
    }
    stream(session, &mut incoming, &mut cmds, ev, host_supports_configure, host_devices, host_displays).await
}

struct Clock {
    /// (rtt_us, offset_us) samples; offset = host clock - client clock.
    samples: VecDeque<(u64, i64)>,
}

impl Clock {
    fn add(&mut self, rtt: u64, offset: i64) {
        self.samples.push_back((rtt, offset));
        if self.samples.len() > 20 {
            self.samples.pop_front();
        }
    }
    fn offset(&self) -> Option<i64> {
        self.samples.iter().min_by_key(|s| s.0).map(|s| s.1)
    }
    fn rtt_ms(&self) -> f32 {
        let n = self.samples.len().min(5);
        if n == 0 {
            return 0.0;
        }
        self.samples.iter().rev().take(n).map(|s| s.0 as f32).sum::<f32>() / n as f32 / 1000.0
    }
}

async fn stream(
    session: Session,
    incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    cmds: &mut mpsc::UnboundedReceiver<Cmd>,
    ev: Arc<dyn Fn(Event) + Send + Sync>,
    host_supports_configure: bool,
    host_devices: bool,
    host_displays: bool,
) -> Result<()> {
    let mut ping = tokio::time::interval(Duration::from_millis(500));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    let mut clock = Clock { samples: VecDeque::new() };
    let mut path = PathKind::Relay;
    let mut order = FrameOrder::default();
    let mut last_key_req = tokio::time::Instant::now() - Duration::from_secs(5);
    let mut frames = 0u32;
    let mut bytes = 0usize;
    let mut lat_sum = 0i64;
    let mut lat_n = 0i64;
    let mut host_stats: Option<HostStats> = None;
    let mut window_start = tokio::time::Instant::now();
    // Extra displays: frame order and when each last asked for a keyframe.
    let mut extra: std::collections::HashMap<u8, (FrameOrder, tokio::time::Instant)> = Default::default();
    loop {
        let rtt_ms = session.direct_rtt_ms().unwrap_or_else(|| clock.rtt_ms());
        let gap_wait = Duration::from_millis((rtt_ms * 3.0 + 40.0).clamp(60.0, 500.0) as u64);
        tokio::select! {
            biased;
            inc = incoming.recv() => match inc {
                Some(Incoming::Video(h, data)) => {
                    session.send_dgram(&Msg::FrameAck { id: h.frame_id });
                    for (h, data) in order.push(h, data, tokio::time::Instant::now()) {
                        let latency_us = clock.offset().map(|o| now_us() as i64 - (h.capture_us as i64 - o)).unwrap_or(-1);
                        if latency_us >= 0 {
                            lat_sum += latency_us;
                            lat_n += 1;
                        }
                        frames += 1;
                        bytes += data.len();
                        ev(Event::Video { header: h, data, latency_us });
                    }
                    if order.need_key && last_key_req.elapsed() > Duration::from_millis(300) {
                        last_key_req = tokio::time::Instant::now();
                        session.send(&Msg::RequestKeyframe);
                    }
                }
                Some(Incoming::Msg(m)) => match m {
                    Msg::Pong { t_us, host_us } => {
                        let now = now_us();
                        let rtt = now.saturating_sub(t_us);
                        let offset = host_us as i64 - (t_us + rtt / 2) as i64;
                        clock.add(rtt, offset);
                    }
                    Msg::Cursor { id, visible, shape } => ev(Event::Cursor { id, visible, shape }),
                    Msg::Clipboard { items } => ev(Event::Clipboard(items)),
                    Msg::HostInfo(h) => ev(Event::HostInfo(h)),
                    Msg::Stats(s) => host_stats = Some(s),
                    Msg::Devices { mic, camera, camera_format } => ev(Event::Devices { mic, camera, camera_format }),
                    Msg::CameraKeyframe => ev(Event::CameraKeyframe),
                    Msg::WakeInfo { adapters } => ev(Event::WakeInfo(adapters)),
                    _ => {}
                },
                Some(Incoming::Audio(h, data)) => ev(Event::Audio { seq: h.seq, data }),
                Some(Incoming::DisplayVideo(display, h, data)) => {
                    session.send_dgram(&Msg::DisplayFrameAck { display, id: h.frame_id });
                    let now = tokio::time::Instant::now();
                    let (o, asked) = extra.entry(display).or_insert_with(|| (FrameOrder::default(), now - Duration::from_secs(5)));
                    for (header, data) in o.push(h, data, now) {
                        ev(Event::DisplayVideo { display, header, data });
                    }
                    if o.deadline(gap_wait).is_some_and(|t| t <= now) {
                        o.give_up();
                    }
                    if o.need_key && asked.elapsed() > Duration::from_millis(300) {
                        *asked = now;
                        session.send(&Msg::DisplayKeyframe { display });
                    }
                }
                Some(Incoming::Mic(..)) | Some(Incoming::Camera(..)) => {}
                Some(Incoming::Path(p)) => {
                    path = p;
                    // Frames in flight on the old path may be dropped or arrive out of order:
                    // wait for a clean keyframe on the new path so the switch is glitch-free.
                    order.resync();
                    for (&display, (o, asked)) in extra.iter_mut() {
                        o.resync();
                        *asked = tokio::time::Instant::now();
                        session.send(&Msg::DisplayKeyframe { display });
                    }
                    if last_key_req.elapsed() > Duration::from_millis(100) {
                        last_key_req = tokio::time::Instant::now();
                        session.send(&Msg::RequestKeyframe);
                    }
                    ev(Event::Path(p));
                }
                Some(Incoming::Closed(r)) if r == glide_core::auth::ENDED_AT_PC => anyhow::bail!(ConnectError::EndedAtPc),
                Some(Incoming::Closed(r)) => anyhow::bail!(if r.is_empty() { "The connection was closed.".to_string() } else { r }),
                None => anyhow::bail!("The connection was closed."),
            },
            c = cmds.recv() => match c {
                Some(Cmd::Input(e)) => session.send(&Msg::Input(e)),
                Some(Cmd::InputLossy(e)) => session.send_dgram(&Msg::Input(e)),
                Some(Cmd::InputOn { display, event, lossy }) => {
                    if host_displays {
                        let m = Msg::InputOn { display, event };
                        if lossy { session.send_dgram(&m) } else { session.send(&m) }
                    }
                }
                Some(Cmd::Msg(m)) => {
                    match &m {
                        // Older PCs can't decode it (it would hold up later messages).
                        Msg::OfferDevices { .. } if !host_devices => continue,
                        Msg::ConfigureExtraDisplays { .. } | Msg::DisplayKeyframe { .. } if !host_displays => continue,
                        Msg::ConfigureExtraDisplays { displays } if displays.is_empty() => extra.clear(),
                        Msg::DisplayKeyframe { display } => {
                            if let Some((o, asked)) = extra.get_mut(display) {
                                o.need_key = true;
                                *asked = tokio::time::Instant::now();
                            }
                        }
                        Msg::RequestKeyframe => {
                            order.need_key = true;
                            last_key_req = tokio::time::Instant::now();
                        }
                        Msg::ConfigureStream { resolution, scale_percent, .. } if !host_supports_configure => {
                            // Older PC (< 1.2.0): translate into a 1x SetResolution.
                            if let Some((w, h)) = *resolution {
                                let (w, h) = if *scale_percent > 100 {
                                    let s = (*scale_percent as f64 / 100.0).max(1.0);
                                    (((w as f64 / s).round() as u32 + 1) & !1, ((h as f64 / s).round() as u32 + 1) & !1)
                                } else {
                                    (w, h)
                                };
                                session.send(&Msg::SetResolution { id: 0, width: w, height: h });
                            }
                            continue;
                        }
                        _ => {}
                    }
                    session.send(&m)
                }
                Some(Cmd::Mic { seq, data }) => {
                    if host_devices {
                        session.send_mic(&AudioHeader { seq }, &data);
                    }
                }
                Some(Cmd::Camera { header, data }) => {
                    if host_devices && !session.send_camera(&header, &data) {
                        // The queue is full: the next frame must be a keyframe.
                        ev(Event::CameraKeyframe);
                    }
                }
                Some(Cmd::Password(_)) => {}
                Some(Cmd::Disconnect) | None => {
                    session.close("user disconnected");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    return Ok(());
                }
            },
            // A frame that is still missing after a few round trips is lost:
            // start again from a keyframe.
            _ = sleep_until_opt(order.deadline(gap_wait)) => {
                order.give_up();
                if last_key_req.elapsed() > Duration::from_millis(300) {
                    last_key_req = tokio::time::Instant::now();
                    session.send(&Msg::RequestKeyframe);
                }
            }
            _ = ping.tick() => session.send_dgram(&Msg::Ping { t_us: now_us() }),
            _ = stats_tick.tick() => {
                let secs = window_start.elapsed().as_secs_f32().max(0.001);
                let rtt_ms = match (path, session.direct_rtt_ms()) {
                    (PathKind::Relay, _) | (_, None) => clock.rtt_ms(),
                    (_, Some(r)) => r,
                };
                ev(Event::Stats(ClientStats {
                    path: match path { PathKind::Relay => "relay", PathKind::Direct => "direct", PathKind::DirectLan => "lan" }.into(),
                    rtt_ms,
                    latency_ms: if lat_n > 0 { lat_sum as f32 / lat_n as f32 / 1000.0 } else { 0.0 },
                    fps: frames as f32 / secs,
                    kbps: (bytes as f32 * 8.0 / 1000.0 / secs) as u32,
                    host: host_stats.clone(),
                }));
                frames = 0;
                bytes = 0;
                lat_sum = 0;
                lat_n = 0;
                window_start = tokio::time::Instant::now();
                for (&display, (o, asked)) in extra.iter_mut() {
                    if o.deadline(gap_wait).is_some_and(|t| t <= window_start) {
                        o.give_up();
                    }
                    if o.need_key && asked.elapsed() > Duration::from_millis(300) {
                        *asked = window_start;
                        session.send(&Msg::DisplayKeyframe { display });
                    }
                }
                if session.is_closed() {
                    warn!("session closed");
                }
            }
        }
    }
}

async fn sleep_until_opt(t: Option<tokio::time::Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

/// Puts frames back in order before decoding. Each frame travels on its own
/// stream, so one can finish before the frame sent just ahead of it; waiting a
/// moment for the missing one beats dropping both and asking for a keyframe.
#[derive(Default)]
struct FrameOrder {
    /// The frame to decode next; None takes whatever comes as the start.
    next: Option<u32>,
    held: BTreeMap<u32, (VideoHeader, Bytes)>,
    waiting_since: Option<tokio::time::Instant>,
    /// Only a keyframe can be decoded now.
    need_key: bool,
}

impl FrameOrder {
    /// Frames ready to decode, in order, now that `h` has arrived.
    fn push(&mut self, h: VideoHeader, data: Bytes, now: tokio::time::Instant) -> Vec<(VideoHeader, Bytes)> {
        let id = h.frame_id;
        let behind = |n: u32| (n.wrapping_sub(id) as i32) > 0;
        let mut out = Vec::new();
        if h.is_keyframe() {
            if self.next.is_some_and(behind) && !self.need_key {
                return out; // older than what was already decoded
            }
            self.need_key = false;
            self.held.retain(|&k, _| (k.wrapping_sub(id) as i32) > 0);
            self.next = Some(id.wrapping_add(1));
            out.push((h, data));
        } else if self.need_key {
            return out;
        } else {
            match self.next {
                None => {
                    self.next = Some(id.wrapping_add(1));
                    out.push((h, data));
                }
                Some(n) if n == id => {
                    self.next = Some(id.wrapping_add(1));
                    out.push((h, data));
                }
                Some(n) if behind(n) => return out,
                Some(_) => {
                    self.held.insert(id, (h, data));
                    self.waiting_since.get_or_insert(now);
                    if self.held.len() > 120 {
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

    /// The missing frame never came: decode again from the next keyframe.
    fn give_up(&mut self) {
        self.held.clear();
        self.waiting_since = None;
        self.need_key = true;
    }

    /// After a path change: frames in flight on the old path are gone.
    fn resync(&mut self) {
        self.held.clear();
        self.waiting_since = None;
        self.next = None;
        self.need_key = true;
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    fn frame(id: u32, key: bool) -> (VideoHeader, Bytes) {
        let h = VideoHeader {
            frame_id: id,
            flags: if key { video_flags::KEYFRAME } else { 0 },
            codec: Codec::H264,
            width: 64,
            height: 64,
            capture_us: 0,
            encode_us: 0,
        };
        (h, Bytes::from(vec![id as u8]))
    }

    fn ids(v: Vec<(VideoHeader, Bytes)>) -> Vec<u32> {
        v.into_iter().map(|(h, _)| h.frame_id).collect()
    }

    #[test]
    fn late_frame_is_waited_for() {
        let now = tokio::time::Instant::now();
        let mut o = FrameOrder::default();
        let (h, d) = frame(0, true);
        assert_eq!(ids(o.push(h, d, now)), vec![0]);
        let (h, d) = frame(2, false);
        assert!(o.push(h, d, now).is_empty());
        assert!(o.deadline(Duration::from_millis(60)).is_some());
        let (h, d) = frame(1, false);
        assert_eq!(ids(o.push(h, d, now)), vec![1, 2]);
        assert!(o.deadline(Duration::from_millis(60)).is_none());
        assert!(!o.need_key);
    }

    #[test]
    fn lost_frame_waits_for_a_keyframe() {
        let now = tokio::time::Instant::now();
        let mut o = FrameOrder::default();
        let (h, d) = frame(0, true);
        o.push(h, d, now);
        let (h, d) = frame(2, false);
        o.push(h, d, now);
        o.give_up();
        assert!(o.need_key);
        let (h, d) = frame(3, false);
        assert!(o.push(h, d, now).is_empty());
        let (h, d) = frame(4, true);
        assert_eq!(ids(o.push(h, d, now)), vec![4]);
        let (h, d) = frame(5, false);
        assert_eq!(ids(o.push(h, d, now)), vec![5]);
    }

    #[test]
    fn keyframe_overtakes_a_gap() {
        let now = tokio::time::Instant::now();
        let mut o = FrameOrder::default();
        let (h, d) = frame(0, true);
        o.push(h, d, now);
        let (h, d) = frame(3, false);
        o.push(h, d, now);
        let (h, d) = frame(2, true);
        assert_eq!(ids(o.push(h, d, now)), vec![2, 3]);
        let (h, d) = frame(1, false);
        assert!(o.push(h, d, now).is_empty());
        assert!(o.deadline(Duration::from_millis(60)).is_none());
    }
}
