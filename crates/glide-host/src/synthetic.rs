//! Synthetic host: a moving test pattern that echoes input, used to exercise
//! the whole pipeline (relay, crypto, P2P, client decode and input) on any OS.

use crate::engine::*;
use crate::h264::SoftEncoder;
use glide_core::*;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

pub struct SyntheticBackend;

const DISPLAYS: [(u32, u32); 2] = [(1280, 800), (1920, 1080)];

impl Backend for SyntheticBackend {
    fn host_info(&self) -> HostInfo {
        HostInfo {
            name: crate::server::host_name(),
            user: std::env::var("USER").unwrap_or_default(),
            // GLIDE_SYNTHETIC_OS ("macOS 15.2"…) passes it off as another system, for clients' tests.
            os: std::env::var("GLIDE_SYNTHETIC_OS").unwrap_or_else(|_| "Synthetic test host".into()),
            version: VERSION.into(),
            displays: DISPLAYS
                .iter()
                .enumerate()
                .map(|(i, &(w, h))| DisplayInfo {
                    id: i as u32,
                    name: format!("Display {}", i + 1),
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    refresh_hz: 60,
                    scale_percent: 100,
                    primary: i == 0,
                    modes: vec![(w, h)],
                })
                .collect(),
            active_display: 0,
            desktop: DesktopState::Normal,
        }
    }

    fn open(&self) -> anyhow::Result<EngineLink> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let info = self.host_info();
        std::thread::Builder::new().name("synthetic".into()).spawn(move || run(cmd_rx, ev_tx, info))?;
        Ok(EngineLink { cmd: Box::new(cmd_tx), events: ev_rx })
    }
}

struct State {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    mouse: (usize, usize),
    pressed: bool,
    text: String,
    clip: String,
    frame: u32,
}

/// Streams a test tone while sound is on, until dropped.
struct ToneStream {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ToneStream {
    fn start(ev: UnboundedSender<AgentEvent>) -> ToneStream {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("synthetic-audio".into())
            .spawn(move || {
                let Some(mut enc) = glide_core::audio::Encoder::new(96_000) else { return };
                let mut tone = glide_core::audio::TestTone::new();
                let mut seq = 0u32;
                let mut next = Instant::now();
                while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(data) = enc.encode(&tone.frame()) {
                        if ev.send(AgentEvent::Audio { seq, data }).is_err() {
                            return;
                        }
                        seq = seq.wrapping_add(1);
                    }
                    next += Duration::from_millis(10);
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
            })
            .ok();
        ToneStream { stop }
    }
}

impl Drop for ToneStream {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The Mac's microphone and camera on the synthetic host: decoded and
/// counted, so a test can see they arrive intact.
struct SynthDevices {
    mic_packets: u64,
    mic_level: f32,
    mic_dec: Option<glide_core::audio::Decoder>,
    pcm: Vec<f32>,
    cam: Option<crate::devices::CameraDecoder>,
    cam_frames: u64,
    cam_size: (u32, u32),
    keys: crate::devices::KeyRequests,
    logged: Instant,
}

impl SynthDevices {
    fn new() -> SynthDevices {
        SynthDevices {
            mic_packets: 0,
            mic_level: 0.0,
            mic_dec: None,
            pcm: Vec::new(),
            cam: None,
            cam_frames: 0,
            cam_size: (0, 0),
            keys: crate::devices::KeyRequests::new(),
            logged: Instant::now(),
        }
    }

    fn offer(&mut self, mic: bool, camera: bool, ev: &UnboundedSender<AgentEvent>) {
        let state = |on: bool| if on { DeviceState::InUse } else { DeviceState::Unavailable("Not offered".into()) };
        self.mic_dec = if mic { glide_core::audio::Decoder::new() } else { None };
        self.cam = if camera { crate::devices::CameraDecoder::new().ok() } else { None };
        let _ = ev.send(AgentEvent::Devices {
            mic: state(mic),
            camera: state(camera),
            camera_format: camera.then_some(CameraFormat { width: 1280, height: 720, fps: 30 }),
        });
        if camera {
            let _ = ev.send(AgentEvent::CameraKeyframe);
        }
    }

    fn mic(&mut self, seq: u32, data: &[u8]) {
        let Some(dec) = &mut self.mic_dec else { return };
        self.pcm.clear();
        if dec.decode(seq, data, &mut self.pcm) {
            self.mic_packets += 1;
            let rms = (self.pcm.iter().map(|s| s * s).sum::<f32>() / self.pcm.len().max(1) as f32).sqrt();
            self.mic_level = self.mic_level.max(rms);
        }
        self.log();
    }

    fn camera(&mut self, key: bool, data: &[u8], ev: &UnboundedSender<AgentEvent>) {
        let Some(cam) = &mut self.cam else { return };
        let decoded = cam.decode(data, key).map(|p| p.map(|(w, h, _)| (w, h)));
        match decoded {
            Ok(Some((w, h))) => {
                self.cam_frames += 1;
                self.cam_size = (w, h);
            }
            Ok(None) if cam.need_key => {
                if self.keys.allow() {
                    let _ = ev.send(AgentEvent::CameraKeyframe);
                }
            }
            Ok(None) => {}
            Err(e) => {
                warn!("{e:#}");
                if self.keys.allow() {
                    let _ = ev.send(AgentEvent::CameraKeyframe);
                }
            }
        }
        self.log();
    }

    fn log(&mut self) {
        if self.logged.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.logged = Instant::now();
        info!(
            "devices: mic {} packets (level {:.3}), camera {} frames {}x{}",
            self.mic_packets, self.mic_level, self.cam_frames, self.cam_size.0, self.cam_size.1
        );
        self.mic_level = 0.0;
    }
}

fn run(cmd_rx: Receiver<AgentCmd>, ev: UnboundedSender<AgentEvent>, mut info: HostInfo) {
    let mut devices = SynthDevices::new();
    let mut params: Option<StartParams> = None;
    let mut tone: Option<ToneStream> = None;
    let mut pacer = Pacer::new(0);
    let mut enc: Option<SoftEncoder> = None;
    let mut st = State::new(DISPLAYS[0].0 as usize, DISPLAYS[0].1 as usize);
    let mut next_frame = Instant::now();
    let mut frame_id = 0u32;
    let mut want_key = true;
    let mut stats_at = Instant::now();
    let mut frames_in_sec = 0u32;
    let mut bytes_in_sec = 0usize;
    let mut encode_us_sum = 0u64;
    let mut dirty = true;
    let mut last_change = Instant::now();
    let mut refines = 0u32;
    let start = Instant::now();
    let motion = std::env::var_os("GLIDE_SYNTHETIC_MOTION").is_some();
    // GLIDE_SYNTHETIC_END_AFTER=S: S seconds into a session, as if someone at
    // the computer pressed Ctrl three times.
    let end_after = std::env::var("GLIDE_SYNTHETIC_END_AFTER").ok().and_then(|v| v.parse::<f64>().ok()).map(Duration::from_secs_f64);
    let mut started_at: Option<Instant> = None;
    let mut extras: Vec<SynthExtra> = Vec::new();
    loop {
        let wait = if params.is_some() { next_frame.saturating_duration_since(Instant::now()) } else { Duration::from_secs(1) };
        let first = match cmd_rx.recv_timeout(wait) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        for cmd in first.into_iter().chain(std::iter::from_fn(|| cmd_rx.try_recv().ok())) {
            match cmd {
                AgentCmd::Start(p) => {
                    pacer = Pacer::new(p.max_bitrate_kbps);
                    let id = p.display.unwrap_or(0).min(DISPLAYS.len() as u32 - 1);
                    st = State::new(DISPLAYS[id as usize].0 as usize, DISPLAYS[id as usize].1 as usize);
                    info.active_display = id;
                    tone = (p.sound == SoundMode::OnThisMac).then(|| ToneStream::start(ev.clone()));
                    params = Some(p);
                    started_at = Some(Instant::now());
                    enc = None;
                    want_key = true;
                    let _ = ev.send(AgentEvent::HostInfo(info.clone()));
                    let _ = ev.send(AgentEvent::Cursor { id: 1, visible: true, shape: Some(arrow_cursor()) });
                }
                AgentCmd::Input(e) => {
                    st.input(e);
                    dirty = true;
                }
                AgentCmd::Ack { id, at_us } => {
                    if let Some(kbps) = pacer.on_ack(id, at_us) {
                        if let Some(e) = &mut enc {
                            e.set_bitrate(kbps);
                        }
                    }
                }
                AgentCmd::RequestKeyframe => want_key = true,
                AgentCmd::SelectDisplay(id) => {
                    let id = id.min(DISPLAYS.len() as u32 - 1);
                    st = State::new(DISPLAYS[id as usize].0 as usize, DISPLAYS[id as usize].1 as usize);
                    info.active_display = id;
                    enc = None;
                    want_key = true;
                    let _ = ev.send(AgentEvent::HostInfo(info.clone()));
                }
                AgentCmd::Clipboard(items) => {
                    let text = items.iter().find(|i| i.kind == ClipKind::Text).map(|t| String::from_utf8_lossy(&t.data).to_string());
                    if let Some(text) = text {
                        st.clip = text;
                        let echo = format!("remote: {}", st.clip);
                        let _ = ev.send(AgentEvent::Clipboard(vec![ClipItem { kind: ClipKind::Text, data: echo.into_bytes() }]));
                        dirty = true;
                    } else if let Some(picture) = items.into_iter().find(|i| i.kind == ClipKind::Png) {
                        // Pictures come back as they are.
                        let _ = ev.send(AgentEvent::Clipboard(vec![picture]));
                    }
                }
                AgentCmd::SetMaxBitrate(k) => pacer.max_kbps = k.max(1000),
                AgentCmd::SetPath(direct) => pacer.set_direct(direct),
                AgentCmd::SetAudio(m) => {
                    if (m == SoundMode::OnThisMac) != tone.is_some() {
                        tone = (m == SoundMode::OnThisMac).then(|| ToneStream::start(ev.clone()));
                    }
                }
                AgentCmd::OfferDevices { mic, camera } => devices.offer(mic, camera, &ev),
                AgentCmd::Mic { seq, data } => devices.mic(seq, &data),
                AgentCmd::Camera { key, data } => devices.camera(key, &data, &ev),
                AgentCmd::ExtraDisplays(specs) => {
                    info!("extra displays: {}", specs.iter().map(|d| format!("{}x{} at {},{}", d.width, d.height, d.x, d.y)).collect::<Vec<_>>().join(", "));
                    extras = specs.iter().take(3).enumerate().map(|(i, d)| SynthExtra::start(i as u8 + 1, d, ev.clone())).collect();
                }
                AgentCmd::InputOn { display, event } => {
                    if let Some(x) = extras.iter().find(|x| x.display == display) {
                        let screen = display;
                        x.inputs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if let InputEvent::MouseButton { down: true, x: px, y: py, .. } = event {
                            info!("display {}: click at {px},{py}", screen);
                        }
                    }
                }
                AgentCmd::DisplayAck { display, id } => {
                    if let Some(x) = extras.iter().find(|x| x.display == display) {
                        x.acked.store(id, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                AgentCmd::DisplayKeyframe(display) => {
                    if let Some(x) = extras.iter().find(|x| x.display == display) {
                        x.key.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                AgentCmd::Shutdown => {
                    for x in &extras {
                        info!(
                            "display {}: {} frames, {} acked, {} input events",
                            x.display,
                            x.sent.load(std::sync::atomic::Ordering::Relaxed),
                            x.acked.load(std::sync::atomic::Ordering::Relaxed),
                            x.inputs.load(std::sync::atomic::Ordering::Relaxed)
                        );
                    }
                    devices.logged = Instant::now() - Duration::from_secs(10);
                    devices.log();
                    return;
                }
                _ => {}
            }
        }
        if let (Some(d), Some(t)) = (end_after, started_at) {
            if t.elapsed() >= d {
                started_at = None;
                let _ = ev.send(AgentEvent::EndedAtPc);
            }
        }
        let Some(p) = &params else { continue };
        let now = Instant::now();
        if now < next_frame {
            continue;
        }
        let fps = p.max_fps.clamp(1, 120) as u32;
        next_frame = now + Duration::from_micros(1_000_000 / fps as u64);
        // The pattern animates four times a second (every frame with
        // GLIDE_SYNTHETIC_MOTION, like scrolling or video); a real host only sends on change.
        let animate = if motion { st.frame.wrapping_add(1) } else { (start.elapsed().as_millis() / 250) as u32 };
        if animate != st.frame {
            st.frame = animate;
            dirty = true;
        }
        if dirty {
            last_change = now;
            refines = 0;
        } else if refines < 2 && now.duration_since(last_change) > Duration::from_millis(150 + 100 * refines as u64) {
            refines += 1;
        } else if !want_key {
            continue;
        }
        if !pacer.may_send() {
            continue;
        }
        if enc.is_none() {
            match SoftEncoder::new(st.w, st.h, pacer.target_kbps, fps as f32) {
                Ok(e) => enc = Some(e),
                Err(e) => {
                    let _ = ev.send(AgentEvent::Exited(format!("encoder: {e}")));
                    return;
                }
            }
            want_key = true;
        }
        let capture_us = now_us();
        st.draw(frame_id, pacer.target_kbps);
        let e = enc.as_mut().unwrap();
        if want_key {
            e.force_keyframe();
            want_key = false;
        }
        let t0 = Instant::now();
        let (data, key) = match e.encode(&st.y, &st.u, &st.v, (st.w, st.w / 2, st.w / 2)) {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!("encode failed: {err}");
                want_key = true;
                continue;
            }
        };
        dirty = false;
        if data.is_empty() {
            continue;
        }
        let encode_us = t0.elapsed().as_micros() as u32;
        let mut flags = if key { video_flags::KEYFRAME } else { 0 };
        if refines > 0 {
            flags |= video_flags::REFINE;
        }
        let header = VideoHeader {
            frame_id,
            flags,
            codec: Codec::H264,
            width: st.w as u16,
            height: st.h as u16,
            capture_us,
            encode_us,
        };
        pacer.on_sent(frame_id, now_us(), data.len());
        frames_in_sec += 1;
        bytes_in_sec += data.len();
        encode_us_sum += encode_us as u64;
        frame_id = frame_id.wrapping_add(1);
        let _ = ev.send(AgentEvent::video(&header, data));
        if stats_at.elapsed() >= Duration::from_secs(1) {
            let secs = stats_at.elapsed().as_secs_f32();
            let _ = ev.send(AgentEvent::Stats(HostStats {
                fps: frames_in_sec as f32 / secs,
                bitrate_kbps: (bytes_in_sec as f32 * 8.0 / 1000.0 / secs) as u32,
                target_kbps: pacer.target_kbps,
                encode_ms: if frames_in_sec > 0 { encode_us_sum as f32 / frames_in_sec as f32 / 1000.0 } else { 0.0 },
                encoder: "OpenH264 (synthetic)".into(),
                width: st.w as u32,
                height: st.h as u32,
            }));
            stats_at = Instant::now();
            frames_in_sec = 0;
            bytes_in_sec = 0;
            encode_us_sum = 0;
        }
    }
}

/// An extra screen of the synthetic PC: a test pattern at 15 fps.
struct SynthExtra {
    display: u8,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    key: std::sync::Arc<std::sync::atomic::AtomicBool>,
    acked: std::sync::Arc<std::sync::atomic::AtomicU32>,
    sent: std::sync::Arc<std::sync::atomic::AtomicU32>,
    inputs: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl SynthExtra {
    fn start(display: u8, d: &DisplaySpec, ev: UnboundedSender<AgentEvent>) -> SynthExtra {
        use std::sync::atomic::*;
        let x = SynthExtra {
            display,
            stop: Default::default(),
            key: std::sync::Arc::new(AtomicBool::new(true)),
            acked: std::sync::Arc::new(AtomicU32::new(u32::MAX)),
            sent: Default::default(),
            inputs: Default::default(),
        };
        let (stop, key, acked, sent) = (x.stop.clone(), x.key.clone(), x.acked.clone(), x.sent.clone());
        let (w, h) = ((d.width.clamp(640, 3840) & !15) as usize, (d.height.clamp(480, 2160) & !15) as usize);
        std::thread::spawn(move || {
            let mut st = State::new(w, h);
            let Ok(mut enc) = SoftEncoder::new(w, h, 4000, 15.0) else { return };
            let mut id = 0u32;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(66));
                // Up to 4 frames unacknowledged.
                if id.wrapping_sub(acked.load(Ordering::Relaxed).wrapping_add(1)) >= 4 && !key.load(Ordering::Relaxed) {
                    continue;
                }
                st.frame = st.frame.wrapping_add(1);
                st.draw(id, 4000);
                if key.swap(false, Ordering::Relaxed) {
                    enc.force_keyframe();
                }
                let t0 = Instant::now();
                let Ok((data, k)) = enc.encode(&st.y, &st.u, &st.v, (st.w, st.w / 2, st.w / 2)) else { continue };
                if data.is_empty() {
                    continue;
                }
                let header = VideoHeader {
                    frame_id: id,
                    flags: if k { video_flags::KEYFRAME } else { 0 },
                    codec: Codec::H264,
                    width: w as u16,
                    height: h as u16,
                    capture_us: now_us(),
                    encode_us: t0.elapsed().as_micros() as u32,
                };
                let mut buf = Vec::new();
                header.write(&mut buf);
                let mut hd = [0u8; VideoHeader::LEN];
                hd.copy_from_slice(&buf);
                id = id.wrapping_add(1);
                sent.store(id, Ordering::Relaxed);
                if ev.send(AgentEvent::DisplayVideo { display, header: hd, data }).is_err() {
                    break;
                }
            }
        });
        x
    }
}

impl Drop for SynthExtra {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl State {
    fn new(w: usize, h: usize) -> State {
        State {
            w,
            h,
            y: vec![0; w * h],
            u: vec![128; w * h / 4],
            v: vec![128; w * h / 4],
            mouse: (w / 2, h / 2),
            pressed: false,
            text: String::new(),
            clip: String::new(),
            frame: u32::MAX,
        }
    }

    fn input(&mut self, e: InputEvent) {
        match e {
            InputEvent::MouseMove { x, y, .. } => {
                self.mouse = (x as usize * self.w / 65536, y as usize * self.h / 65536);
            }
            InputEvent::MouseButton { button: MouseButton::Left, down, x, y } => {
                self.pressed = down;
                self.mouse = (x as usize * self.w / 65536, y as usize * self.h / 65536);
            }
            InputEvent::Key { scancode, down: true } => match scancode {
                0x0E => {
                    self.text.pop();
                }
                0x1C => self.text.clear(),
                sc => {
                    if let Some(c) = scancode_char(sc) {
                        self.text.push(c);
                    }
                }
            },
            InputEvent::Text { text } => self.text.push_str(&text.to_uppercase()),
            _ => {}
        }
        if self.text.len() > 40 {
            let cut = self.text.len() - 40;
            self.text.drain(..cut);
        }
    }

    fn draw(&mut self, frame_id: u32, kbps: u32) {
        let (w, h) = (self.w, self.h);
        // Background with a light grid.
        for row in 0..h {
            let line = &mut self.y[row * w..(row + 1) * w];
            let on_row = row % 80 == 0;
            for (x, px) in line.iter_mut().enumerate() {
                *px = if on_row || x % 80 == 0 { 70 } else { 32 };
            }
        }
        self.u.fill(128);
        self.v.fill(128);
        // A bar sweeping across, 4 px per step.
        let bx = (self.frame as usize * 24) % w;
        self.rect(bx, 0, 16.min(w - bx), h, 200, 100, 160);
        // Input echo: a square under the pointer, red while pressed.
        let (mx, my) = self.mouse;
        let (cu, cv) = if self.pressed { (90, 240) } else { (128, 128) };
        self.rect(mx.saturating_sub(10), my.saturating_sub(10), 20, 20, 235, cu, cv);
        let header = format!("GLIDE TEST  FRAME {frame_id}  {kbps} KBPS  {w}X{h}");
        self.text_at(24, 24, &header, 3);
        let typed = format!("TYPED: {}", self.text);
        self.text_at(24, 70, &typed, 3);
        let clip = format!("CLIPBOARD: {}", self.clip.to_uppercase().chars().take(40).collect::<String>());
        self.text_at(24, 110, &clip, 3);
    }

    fn rect(&mut self, x0: usize, y0: usize, rw: usize, rh: usize, yv: u8, uv: u8, vv: u8) {
        let (w, h) = (self.w, self.h);
        for y in y0..(y0 + rh).min(h) {
            for x in x0..(x0 + rw).min(w) {
                self.y[y * w + x] = yv;
            }
        }
        for y in y0 / 2..((y0 + rh) / 2).min(h / 2) {
            for x in x0 / 2..((x0 + rw) / 2).min(w / 2) {
                self.u[y * (w / 2) + x] = uv;
                self.v[y * (w / 2) + x] = vv;
            }
        }
    }

    fn text_at(&mut self, x: usize, y: usize, s: &str, scale: usize) {
        let mut cx = x;
        for ch in s.chars() {
            let g = glyph(ch.to_ascii_uppercase());
            for (col, bits) in g.iter().enumerate() {
                for row in 0..7 {
                    if bits >> row & 1 == 1 {
                        for dy in 0..scale {
                            for dx in 0..scale {
                                let px = cx + col * scale + dx;
                                let py = y + row * scale + dy;
                                if px < self.w && py < self.h {
                                    self.y[py * self.w + px] = 235;
                                }
                            }
                        }
                    }
                }
            }
            cx += 6 * scale;
        }
    }
}

fn scancode_char(sc: u16) -> Option<char> {
    const ROW1: &str = "QWERTYUIOP";
    const ROW2: &str = "ASDFGHJKL";
    const ROW3: &str = "ZXCVBNM";
    const NUM: &str = "1234567890";
    match sc {
        0x02..=0x0B => NUM.chars().nth((sc - 0x02) as usize),
        0x10..=0x19 => ROW1.chars().nth((sc - 0x10) as usize),
        0x1E..=0x26 => ROW2.chars().nth((sc - 0x1E) as usize),
        0x2C..=0x32 => ROW3.chars().nth((sc - 0x2C) as usize),
        0x39 => Some(' '),
        _ => None,
    }
}

fn glyph(c: char) -> [u8; 5] {
    match c {
        '0' => [0x3E, 0x51, 0x49, 0x45, 0x3E],
        '1' => [0x00, 0x42, 0x7F, 0x40, 0x00],
        '2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        '3' => [0x21, 0x41, 0x45, 0x4B, 0x31],
        '4' => [0x18, 0x14, 0x12, 0x7F, 0x10],
        '5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        '6' => [0x3C, 0x4A, 0x49, 0x49, 0x30],
        '7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        '8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        '9' => [0x06, 0x49, 0x49, 0x29, 0x1E],
        'A' => [0x7E, 0x11, 0x11, 0x11, 0x7E],
        'B' => [0x7F, 0x49, 0x49, 0x49, 0x36],
        'C' => [0x3E, 0x41, 0x41, 0x41, 0x22],
        'D' => [0x7F, 0x41, 0x41, 0x22, 0x1C],
        'E' => [0x7F, 0x49, 0x49, 0x49, 0x41],
        'F' => [0x7F, 0x09, 0x09, 0x09, 0x01],
        'G' => [0x3E, 0x41, 0x49, 0x49, 0x7A],
        'H' => [0x7F, 0x08, 0x08, 0x08, 0x7F],
        'I' => [0x00, 0x41, 0x7F, 0x41, 0x00],
        'J' => [0x20, 0x40, 0x41, 0x3F, 0x01],
        'K' => [0x7F, 0x08, 0x14, 0x22, 0x41],
        'L' => [0x7F, 0x40, 0x40, 0x40, 0x40],
        'M' => [0x7F, 0x02, 0x0C, 0x02, 0x7F],
        'N' => [0x7F, 0x04, 0x08, 0x10, 0x7F],
        'O' => [0x3E, 0x41, 0x41, 0x41, 0x3E],
        'P' => [0x7F, 0x09, 0x09, 0x09, 0x06],
        'Q' => [0x3E, 0x41, 0x51, 0x21, 0x5E],
        'R' => [0x7F, 0x09, 0x19, 0x29, 0x46],
        'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        'T' => [0x01, 0x01, 0x7F, 0x01, 0x01],
        'U' => [0x3F, 0x40, 0x40, 0x40, 0x3F],
        'V' => [0x1F, 0x20, 0x40, 0x20, 0x1F],
        'W' => [0x3F, 0x40, 0x38, 0x40, 0x3F],
        'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        '.' => [0x00, 0x60, 0x60, 0x00, 0x00],
        ':' => [0x00, 0x36, 0x36, 0x00, 0x00],
        '-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        '/' => [0x20, 0x10, 0x08, 0x04, 0x02],
        '_' => [0x40, 0x40, 0x40, 0x40, 0x40],
        _ => [0; 5],
    }
}

/// A plain arrow so the client has a shape before a real one arrives.
pub fn arrow_cursor() -> CursorShape {
    let (w, h) = (12usize, 19usize);
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        let span = if y < 12 { y + 1 } else { 0 };
        for x in 0..w {
            let inside = x < span || (y >= 12 && ((y < 17 && (x == 5 || x == 6) && y - 12 < 5) || x < 1));
            let edge = x == 0 || x + 1 == span || y == 12 && x < 8;
            let i = (y * w + x) * 4;
            if inside {
                let c = if edge { 0 } else { 255 };
                rgba[i..i + 4].copy_from_slice(&[c, c, c, 255]);
            }
        }
    }
    CursorShape { width: w as u16, height: h as u16, hot_x: 0, hot_y: 0, rgba }
}
