//! The Linux media engine: GNOME's screens through Mutter and PipeWire,
//! converted where they changed, encoded and paced as on Windows (refinement
//! passes on a still screen, the bitrate from the pacer, keyframes on
//! request), with input, the pointer's shape, the clipboard and the sound.
//!
//! The main screen is the monitor in a signed-in session, or a virtual
//! monitor at the viewer's exact size in the headless shell (or a session
//! without monitors); resizing the stream resizes that monitor. Extra
//! displays are more virtual monitors beside it. Whatever goes wrong, the
//! viewer gets a picture: a message, while the desktop comes back.

use super::capture::{self, Screen};
use super::desktop::{Awake, Desktop, Mode};
use super::encode::{self, Encoder, Picture};
use super::input::{self, InputCmd, Target};
use super::mutter::{self, Recording, Session};
use super::notify::Notify;
use super::{audio, clipboard, placeholder, pw};
use crate::engine::{AgentCmd, AgentEvent, Backend, CmdSink, EngineLink, Pacer};
use anyhow::{Context, Result, anyhow};
use glide_core::*;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub type Emit = Arc<dyn Fn(AgentEvent) + Send + Sync>;

pub struct LinuxBackend {
    pub desktop: Arc<Desktop>,
}

struct Cmds {
    tx: Sender<AgentCmd>,
    wake: Arc<Notify>,
}

impl CmdSink for Cmds {
    fn send(&self, cmd: AgentCmd) {
        let _ = self.tx.send(cmd);
        self.wake.bump();
    }
}

impl Backend for LinuxBackend {
    fn host_info(&self) -> HostInfo {
        self.desktop.host_info()
    }

    fn open(&self) -> Result<EngineLink> {
        let (tx, rx) = channel();
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let emit: Emit = Arc::new(move |e| {
            let _ = ev_tx.send(e);
        });
        let wake = Arc::new(Notify::default());
        let (w, desktop) = (wake.clone(), self.desktop.clone());
        std::thread::Builder::new().name("engine".into()).spawn(move || Engine::new(w, emit, desktop).run(rx))?;
        Ok(EngineLink { cmd: Box::new(Cmds { tx, wake }), events: ev_rx })
    }
}

/// Once the picture stops changing, it is sent again with more detail a few
/// times, so text ends up as sharp as on the computer itself.
fn refine_after(passes: u32) -> Option<Duration> {
    match passes {
        0 => Some(Duration::from_millis(120)),
        1 => Some(Duration::from_millis(400)),
        2 => Some(Duration::from_millis(1000)),
        _ => None,
    }
}

pub fn fit_size(w: u32, h: u32) -> (u32, u32) {
    (w.clamp(640, 7680) & !1, h.clamp(480, 4320) & !1)
}

/// The frame rate a virtual monitor runs at for a viewer that shows `max_fps`.
fn refresh_for(max_fps: u8) -> u32 {
    if max_fps > 60 { 120 } else { 60 }
}

/// FNV-1a over the picture, as the Windows host names cursor shapes.
fn shape_id(s: &CursorShape) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in [s.width.to_le_bytes(), s.height.to_le_bytes(), s.hot_x.to_le_bytes(), s.hot_y.to_le_bytes()].concat().iter().chain(&s.rgba) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The main screen being recorded.
struct Live {
    session: Arc<Session>,
    rec: Recording,
    screen: Screen,
    /// A virtual monitor (sized by us), else a real one.
    virt: bool,
    name: String,
    size: (u32, u32),
    extras: Vec<ExtraStream>,
}

impl Live {
    fn target(&self) -> Target {
        Target { session: self.session.clone(), stream: self.rec.path.clone(), w: self.size.0, h: self.size.1 }
    }
}

struct Engine {
    wake: Arc<Notify>,
    emit: Emit,
    desktop: Arc<Desktop>,
    lp: Option<Arc<pw::Loop>>,
    params: Option<StartParams>,
    display_id: u32,
    /// The viewer's size, for virtual monitors.
    fit: Option<(u32, u32)>,
    scale_percent: u32,
    extra_specs: Vec<DisplaySpec>,
    live: Option<Live>,
    clip: Option<clipboard::Clipboard>,
    clip_mode: ClipboardMode,
    clip_local: Arc<AtomicU8>,
    input: Sender<InputCmd>,
    audio: Option<audio::AudioStream>,
    awake: Option<Awake>,
    pic: Option<Picture>,
    /// The message shown instead of a screen.
    message: Option<String>,
    enc: Option<Encoder>,
    /// The size `enc` was made for.
    enc_size: (u32, u32),
    pacer: Pacer,
    frame_id: u32,
    want_key: bool,
    dirty: bool,
    last_change: Instant,
    refines: u32,
    last_encode: Instant,
    sent_shapes: HashSet<u64>,
    last_cursor: Option<(u64, bool)>,
    cursor_shape: Option<CursorShape>,
    retry_at: Instant,
    failures: u32,
    last_error: String,
    software_only: bool,
    key_requests: Vec<Instant>,
    hw_failures: Vec<Instant>,
    /// Since when the pacer has held pictures back for want of
    /// acknowledgements, and whether that was logged.
    held_since: Option<(Instant, bool)>,
    info_gen: u64,
    stats_at: Instant,
    s_frames: u32,
    s_bytes: usize,
    s_enc: u64,
    told_unlock: bool,
}

impl Engine {
    fn new(wake: Arc<Notify>, emit: Emit, desktop: Arc<Desktop>) -> Engine {
        Engine {
            wake,
            emit,
            info_gen: desktop.generation(),
            desktop,
            lp: None,
            params: None,
            display_id: 0,
            fit: None,
            scale_percent: 100,
            extra_specs: Vec::new(),
            live: None,
            clip: None,
            clip_mode: ClipboardMode::Bidirectional,
            clip_local: Arc::new(AtomicU8::new(1)),
            input: input::spawn(),
            audio: None,
            awake: None,
            pic: None,
            message: None,
            enc: None,
            enc_size: (0, 0),
            pacer: Pacer::new(0),
            frame_id: 0,
            want_key: true,
            dirty: false,
            last_change: Instant::now(),
            refines: 0,
            last_encode: Instant::now() - Duration::from_secs(1),
            sent_shapes: HashSet::new(),
            last_cursor: None,
            cursor_shape: None,
            retry_at: Instant::now(),
            failures: 0,
            last_error: String::new(),
            software_only: false,
            key_requests: Vec::new(),
            hw_failures: Vec::new(),
            held_since: None,
            stats_at: Instant::now(),
            s_frames: 0,
            s_bytes: 0,
            s_enc: 0,
            told_unlock: false,
        }
    }

    fn fps(&self) -> u32 {
        self.params.as_ref().map_or(60, |p| (p.max_fps as u32).clamp(10, 120))
    }

    fn run(mut self, cmds: Receiver<AgentCmd>) {
        loop {
            let seen = self.wake.seen();
            let mut stop = false;
            loop {
                match cmds.try_recv() {
                    Ok(AgentCmd::Shutdown) => stop = true,
                    Ok(cmd) => self.command(cmd),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        stop = true;
                        break;
                    }
                }
            }
            self.clip_local.store(self.clip_mode.to_local() as u8, Ordering::Relaxed);
            if stop {
                break;
            }
            if self.params.is_none() {
                self.wake.wait(seen, Duration::from_millis(500));
                continue;
            }
            let wait = self.step();
            self.wake.wait(seen, wait);
        }
        let _ = self.input.send(InputCmd::Stop);
        info!("engine stopped");
    }

    fn command(&mut self, cmd: AgentCmd) {
        match cmd {
            AgentCmd::Start(p) => {
                self.audio = (p.sound == SoundMode::OnThisMac).then(|| audio::AudioStream::start(self.emit.clone()));
                self.pacer = Pacer::new(p.max_bitrate_kbps);
                self.display_id = p.display.unwrap_or(0);
                self.clip_mode = p.clipboard;
                if let Some((w, h)) = p.resolution {
                    self.fit = Some(fit_size(w, h));
                }
                self.params = Some(p);
                self.awake.get_or_insert_with(Awake::hold);
                self.resize_virtual();
                self.want_key = true;
                self.sent_shapes.clear();
                self.last_cursor = None;
            }
            AgentCmd::Input(e) => {
                let _ = self.input.send(InputCmd::Event(e));
            }
            AgentCmd::Ack { id, at_us } => {
                if let Some(k) = self.pacer.on_ack(id, at_us) {
                    if let Some(e) = &mut self.enc {
                        e.set_bitrate(k);
                    }
                    if let Some(l) = &self.live {
                        for x in &l.extras {
                            x.send(ExtraCmd::Bitrate(k));
                        }
                    }
                }
            }
            AgentCmd::RequestKeyframe => {
                self.want_key = true;
                if self.enc.as_ref().is_some_and(Encoder::is_hardware) && !self.software_only {
                    self.key_requests.retain(|t| t.elapsed() < Duration::from_secs(10));
                    self.key_requests.push(Instant::now());
                    if self.key_requests.len() >= 8 {
                        warn!("the viewer keeps failing to decode the hardware encoder's output; switching to software");
                        self.key_requests.clear();
                        self.software_only = true;
                        self.enc = None;
                    }
                }
            }
            AgentCmd::SelectDisplay(id) => {
                if id != self.display_id && self.live.as_ref().is_none_or(|l| !l.virt) {
                    self.display_id = id;
                    self.drop_live("another screen");
                }
            }
            AgentCmd::SetResolution { width, height, .. } => {
                self.fit = Some(fit_size(width, height));
                self.resize_virtual();
            }
            AgentCmd::RestoreResolution { .. } => {}
            AgentCmd::ConfigureStream { resolution, scale_percent, max_fps, .. } => {
                if scale_percent >= 100 {
                    self.scale_percent = scale_percent.clamp(100, 300);
                }
                if let Some((w, h)) = resolution {
                    self.fit = Some(fit_size(w, h));
                }
                let mut fps_changed = false;
                if let Some(p) = &mut self.params {
                    if max_fps > 0 && p.max_fps != max_fps {
                        p.max_fps = max_fps;
                        fps_changed = true;
                    }
                }
                // Before Start, Start applies it.
                if self.params.is_some() {
                    self.resize_virtual();
                    if fps_changed {
                        self.enc = None;
                        self.want_key = true;
                    }
                }
            }
            AgentCmd::SetCapabilities { .. } => {}
            AgentCmd::Clipboard(items) => {
                if self.clip_mode.to_remote() {
                    if let Some(c) = &self.clip {
                        c.set(items);
                    }
                }
            }
            AgentCmd::SetClipboardMode(m) => self.clip_mode = m,
            AgentCmd::SetAudio(m) => {
                if (m == SoundMode::OnThisMac) != self.audio.is_some() {
                    self.audio = (m == SoundMode::OnThisMac).then(|| audio::AudioStream::start(self.emit.clone()));
                }
            }
            AgentCmd::SetMaxBitrate(k) => self.pacer.max_kbps = k.max(1000),
            AgentCmd::SetPath(direct) => {
                self.pacer.set_direct(direct);
                if let Some(e) = &mut self.enc {
                    e.set_bitrate(self.pacer.target_kbps);
                }
            }
            AgentCmd::Unlock(_) | AgentCmd::SecureAttention => {
                if !self.told_unlock {
                    self.told_unlock = true;
                    info!("unlocking the screen from the Mac isn't supported on Linux");
                }
            }
            AgentCmd::Shutdown => {}
            AgentCmd::OfferDevices { mic, camera } => {
                if mic || camera {
                    let why = DeviceState::Unavailable("Not available on Linux.".into());
                    (self.emit)(AgentEvent::Devices { mic: why.clone(), camera: why, camera_format: None });
                }
            }
            AgentCmd::Mic { .. } | AgentCmd::Camera { .. } => {}
            AgentCmd::ExtraDisplays(specs) => {
                let specs: Vec<DisplaySpec> = specs.into_iter().take(3).collect();
                if specs != self.extra_specs {
                    info!("extra displays: {}", specs.iter().map(|d| format!("{}x{}", d.width, d.height)).collect::<Vec<_>>().join(", "));
                    self.extra_specs = specs;
                    self.sync_extras();
                }
            }
            AgentCmd::InputOn { display, event } => {
                if let Some(x) = self.live.as_ref().and_then(|l| l.extras.iter().find(|x| x.display == display)) {
                    let _ = self.input.send(InputCmd::On(x.target.clone(), event));
                }
            }
            AgentCmd::DisplayAck { display, id } => self.to_extra(display, ExtraCmd::Ack(id)),
            AgentCmd::DisplayKeyframe(display) => self.to_extra(display, ExtraCmd::Key),
        }
    }

    fn to_extra(&self, display: u8, cmd: ExtraCmd) {
        if let Some(x) = self.live.as_ref().and_then(|l| l.extras.iter().find(|x| x.display == display)) {
            x.send(cmd);
        }
    }

    /// A virtual main screen follows the viewer's size (and scale).
    fn resize_virtual(&mut self) {
        let fps = self.params.as_ref().map_or(60, |p| refresh_for(p.max_fps));
        let (Some(l), Some(size)) = (&self.live, self.fit) else { return };
        if !l.virt {
            return;
        }
        if l.size != size {
            info!("resizing the virtual monitor to {}x{}", size.0, size.1);
            l.screen.resize(size, fps);
        } else {
            apply_scale(&l.session, self.scale_percent);
        }
    }

    fn drop_live(&mut self, why: &str) {
        if let Some(l) = self.live.take() {
            info!("screen closed: {why}");
            let _ = self.input.send(InputCmd::Main(None));
            self.clip = None;
            drop(l);
        }
        self.retry_at = Instant::now();
    }

    /// One turn: keeps a source, takes in what changed, encodes when due.
    /// Returns how long to wait for news.
    fn step(&mut self) -> Duration {
        let fps = self.fps();
        self.pacer.set_fps(fps);
        let generation = self.desktop.generation();
        if generation != self.info_gen {
            self.info_gen = generation;
            (self.emit)(AgentEvent::HostInfo(self.desktop.host_info()));
        }
        // ---- source ----
        if let Some(l) = &self.live {
            let gone = if l.session.closed() {
                Some("the remote desktop session closed".to_string())
            } else {
                l.screen.error()
            };
            if let Some(why) = gone {
                self.drop_live(&why);
                self.retry_at = Instant::now() + Duration::from_millis(500);
            }
        }
        if self.live.is_none() {
            self.ensure_source();
        }
        // ---- what changed ----
        let now = Instant::now();
        if let Some(l) = &mut self.live {
            if let Some(size) = l.screen.size().filter(|s| *s != l.size) {
                l.size = size;
                let _ = self.input.send(InputCmd::Main(Some(l.target())));
                if l.virt {
                    apply_scale(&l.session, self.scale_percent);
                }
            }
            if l.screen.has_frame() {
                self.dirty = true;
                self.last_change = now;
                self.refines = 0;
            }
        }
        self.cursor();
        // ---- encode ----
        let refine_due = !self.dirty && refine_after(self.refines).is_some_and(|d| now.duration_since(self.last_change) > d);
        if !(self.dirty || self.want_key || refine_due) {
            // Wake for the next refinement pass, or news.
            return refine_after(self.refines)
                .map(|d| (self.last_change + d).saturating_duration_since(now) + Duration::from_millis(1))
                .unwrap_or(Duration::from_millis(250))
                .min(Duration::from_millis(250));
        }
        if !self.pacer.may_send() {
            // Pictures sent and never acknowledged mean the viewer can't
            // show them; say so once.
            let (since, said) = self.held_since.get_or_insert((now, false));
            if !*said && since.elapsed() > Duration::from_secs(3) {
                *said = true;
                warn!("no acknowledgement from the viewer for 3 s ({} pictures sent)", self.frame_id);
            }
            // An acknowledgement wakes us.
            return Duration::from_millis(50);
        }
        self.held_since = None;
        let min_gap = Duration::from_micros(850_000 / fps as u64);
        let since = now.duration_since(self.last_encode);
        if since < min_gap && !self.want_key {
            return (min_gap - since).min(Duration::from_millis(4));
        }
        let refine = refine_due && !self.dirty;
        let sent = self.encode(refine);
        self.stats();
        // Nothing to send yet (no picture so far): a frame wakes us.
        if sent { Duration::ZERO } else { Duration::from_millis(50) }
    }

    fn show_message(&mut self, text: &str) {
        if self.message.as_deref() == Some(text) && self.pic.is_some() {
            return;
        }
        let (w, h) = self.fit.unwrap_or((1280, 720));
        self.pic = Some(placeholder::picture(w, h, text));
        self.message = Some(text.to_string());
        self.dirty = true;
        self.want_key = true;
        self.last_change = Instant::now();
        self.refines = 0;
    }

    fn ensure_source(&mut self) {
        if Instant::now() < self.retry_at {
            return;
        }
        match self.desktop.mode() {
            Mode::Unsupported(why) => {
                self.show_message(&why);
                self.retry_at = Instant::now() + Duration::from_secs(3);
                return;
            }
            Mode::Starting => {
                self.show_message("Starting the desktop…");
                self.retry_at = Instant::now() + Duration::from_millis(500);
                return;
            }
            _ => {}
        }
        if self.desktop.locked() {
            self.show_message("This computer's screen is locked.");
            self.retry_at = Instant::now() + Duration::from_secs(1);
            return;
        }
        match self.open_live() {
            Ok(live) => {
                info!("capturing {} at {}x{}", live.name, live.size.0, live.size.1);
                let _ = self.input.send(InputCmd::Main(Some(live.target())));
                let (emit, local) = (self.emit.clone(), self.clip_local.clone());
                self.clip = clipboard::Clipboard::start(live.session.clone(), move |items| {
                    if local.load(Ordering::Relaxed) == 1 {
                        emit(AgentEvent::Clipboard(items));
                    }
                })
                .map_err(|e| warn!("clipboard: {e:#}"))
                .ok();
                self.live = Some(live);
                self.message = None;
                self.pic = None;
                self.failures = 0;
                self.last_error.clear();
                self.want_key = true;
                self.dirty = false;
                self.sync_extras();
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg != self.last_error {
                    warn!("screen: {msg}");
                    self.last_error = msg;
                }
                self.failures += 1;
                self.retry_at = Instant::now() + Duration::from_millis((500 * self.failures as u64).min(5000));
                if self.pic.is_none() || self.message.is_some() {
                    self.show_message("Waiting for the desktop…");
                }
            }
        }
    }

    fn pw_loop(&mut self) -> Result<Arc<pw::Loop>> {
        if let Some(lp) = &self.lp {
            return Ok(lp.clone());
        }
        let lp = pw::Loop::new("glide-screen").context("PipeWire")?;
        info!("PipeWire {}", pw::version().unwrap_or_default());
        self.lp = Some(lp.clone());
        Ok(lp)
    }

    fn open_live(&mut self) -> Result<Live> {
        let session = Arc::new(Session::new(true)?);
        let headless = self.desktop.mode() == Mode::Headless;
        let monitors = if headless { Vec::new() } else { mutter::monitors(session.bus()).map(|m| m.1).unwrap_or_default() };
        let mut chosen = None;
        if let Some(m) = monitors.get(self.display_id as usize).or(monitors.first()) {
            match session.record_monitor(&m.connector) {
                Ok(rec) => chosen = Some((rec, false, m.name.clone())),
                Err(e) => warn!("recording {}: {e:#}; using a virtual monitor", m.connector),
            }
        }
        let (rec, virt, name) = match chosen {
            Some(c) => c,
            None => (session.record_virtual(true)?, true, "a virtual monitor".to_string()),
        };
        session.start(&rec)?;
        let node = session.node(&rec, Duration::from_secs(5))?;
        let lp = self.pw_loop()?;
        let fps = self.params.as_ref().map_or(60, |p| refresh_for(p.max_fps));
        let want = virt.then(|| self.fit.unwrap_or((1920, 1080)));
        let screen = Screen::open(&lp, node, want, fps, self.wake.clone())?;
        let size = capture::wait_ready(&screen, &self.wake, Duration::from_secs(5))?;
        if virt {
            apply_scale(&session, self.scale_percent);
        }
        Ok(Live { session, rec, screen, virt, name, size, extras: Vec::new() })
    }

    /// Starts or stops extra displays to match what the viewer asked for.
    fn sync_extras(&mut self) {
        let fps = self.fps().min(60);
        let kbps = self.pacer.target_kbps;
        let software = self.software_only;
        let Some(lp) = self.lp.clone() else { return };
        let Some(l) = &mut self.live else { return };
        for x in l.extras.drain(..) {
            l.session.stop_recording(&x.rec);
        }
        for (i, spec) in self.extra_specs.iter().enumerate() {
            let n = i as u8 + 1;
            match open_extra(&l.session, &lp, n, fit_size(spec.width, spec.height), fps, kbps, software, self.emit.clone()) {
                Ok(x) => l.extras.push(x),
                Err(e) => warn!("display {n}: {e:#}"),
            }
        }
    }

    fn cursor(&mut self) {
        let Some(l) = &self.live else { return };
        let Some(ptr) = l.screen.take_pointer() else { return };
        if let Some(shape) = ptr.shape {
            if self.cursor_shape.is_none() {
                info!("pointer: a {}x{} picture", shape.width, shape.height);
            }
            self.cursor_shape = Some(shape);
        }
        // Over an extra display, that display's stream sends the pointer.
        if !ptr.here && !l.extras.is_empty() {
            self.last_cursor = None;
            return;
        }
        let Some(shape) = &self.cursor_shape else { return };
        let id = shape_id(shape);
        if self.last_cursor != Some((id, ptr.visible)) {
            let first = self.sent_shapes.insert(id);
            (self.emit)(AgentEvent::Cursor { id, visible: ptr.visible, shape: first.then(|| shape.clone()) });
            self.last_cursor = Some((id, ptr.visible));
        }
    }

    /// Encodes the newest picture; false when there was nothing to send.
    fn encode(&mut self, refine: bool) -> bool {
        // The newest frame, converted where it changed.
        if let Some(l) = &self.live {
            let pic = self.pic.get_or_insert_with(|| Picture::new(l.size.0 as usize, l.size.1 as usize));
            l.screen.with_frame(|f| pic.update(&f));
        }
        let Some(pic) = &self.pic else { return false };
        if !pic.is_valid() {
            self.dirty = false;
            return false;
        }
        let fps = self.fps();
        if self.enc.as_ref().is_none() || self.enc_size != pic.size() {
            match Encoder::new(pic.w, pic.h, self.pacer.target_kbps, fps, self.software_only) {
                Ok(e) => {
                    encode::log_choice("screen", &e, pic.w, pic.h);
                    self.enc = Some(e);
                    self.enc_size = pic.size();
                    self.want_key = true;
                }
                Err(e) => {
                    warn!("no encoder: {e:#}");
                    (self.emit)(AgentEvent::Exited(format!("encoder: {e}")));
                    self.params = None;
                    return false;
                }
            }
        }
        let enc = self.enc.as_mut().unwrap();
        let refine_kbps = if self.pacer.direct {
            self.pacer.target_kbps.saturating_mul(2).clamp(50_000, 150_000)
        } else {
            self.pacer.target_kbps.saturating_mul(4).min(self.pacer.max_kbps.saturating_mul(2))
        };
        let bumped = refine && refine_kbps > self.pacer.target_kbps;
        if refine {
            self.refines += 1;
            if bumped {
                enc.set_bitrate(refine_kbps);
            }
        }
        let capture_us = now_us();
        let t0 = Instant::now();
        let key = self.want_key;
        let result = enc.encode(pic, key);
        if bumped {
            enc.set_bitrate(self.pacer.target_kbps);
        }
        match result {
            Ok(Some((data, is_key))) => {
                self.want_key = false;
                self.dirty = false;
                self.last_encode = Instant::now();
                let encode_us = t0.elapsed().as_micros() as u32;
                let mut flags = if is_key { video_flags::KEYFRAME } else { 0 };
                if refine {
                    flags |= video_flags::REFINE;
                }
                let header = VideoHeader {
                    frame_id: self.frame_id,
                    flags,
                    codec: Codec::H264,
                    width: pic.w as u16,
                    height: pic.h as u16,
                    capture_us,
                    encode_us,
                };
                self.pacer.on_sent(self.frame_id, now_us(), data.len());
                self.frame_id = self.frame_id.wrapping_add(1);
                self.s_frames += 1;
                self.s_bytes += data.len();
                self.s_enc += encode_us as u64;
                (self.emit)(AgentEvent::video(&header, data));
                true
            }
            Ok(None) => {
                self.dirty = false;
                false
            }
            Err(e) => {
                warn!("encode failed: {e:#}");
                if self.enc.as_ref().is_some_and(Encoder::is_hardware) {
                    self.hw_failures.retain(|t| t.elapsed() < Duration::from_secs(60));
                    self.hw_failures.push(Instant::now());
                    if self.hw_failures.len() >= 3 && !self.software_only {
                        warn!("the hardware encoder keeps failing; switching to software");
                        self.software_only = true;
                    }
                }
                self.enc = None;
                self.want_key = true;
                false
            }
        }
    }

    fn stats(&mut self) {
        if self.stats_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        let secs = self.stats_at.elapsed().as_secs_f32();
        let (width, height) = self.pic.as_ref().map_or((0, 0), Picture::size);
        (self.emit)(AgentEvent::Stats(HostStats {
            fps: self.s_frames as f32 / secs,
            bitrate_kbps: (self.s_bytes as f32 * 8.0 / 1000.0 / secs) as u32,
            target_kbps: self.pacer.target_kbps,
            encode_ms: if self.s_frames > 0 { self.s_enc as f32 / self.s_frames as f32 / 1000.0 } else { 0.0 },
            encoder: self.enc.as_ref().map(Encoder::name).unwrap_or_default(),
            width,
            height,
        }));
        self.stats_at = Instant::now();
        (self.s_frames, self.s_bytes, self.s_enc) = (0, 0, 0);
    }
}

/// Sets a lone virtual monitor's scale to the closest GNOME supports, so a
/// Retina Mac sees the desktop at its usual size.
fn apply_scale(session: &Session, percent: u32) {
    let bus = session.bus();
    let Ok((serial, monitors)) = mutter::monitors(bus) else { return };
    let [m] = monitors.as_slice() else { return };
    let want = percent as f64 / 100.0;
    let scales = mutter::scales(bus, &m.connector);
    let Some(best) = scales.iter().copied().min_by(|a, b| (a - want).abs().total_cmp(&(b - want).abs())) else { return };
    capture::ARROW_SCALE.store((best * 100.0).round() as u32, Ordering::Relaxed);
    if (m.scale - best).abs() < 0.01 {
        return;
    }
    match mutter::arrange(bus, serial, &[(m, 0, 0, best)]) {
        Ok(()) => info!("virtual monitor scale: {:.0}%", best * 100.0),
        Err(e) => warn!("virtual monitor scale: {e:#}"),
    }
}

enum ExtraCmd {
    Key,
    Ack(u32),
    Bitrate(u32),
}

/// One extra Mac screen: a virtual monitor with its own encoder thread.
struct ExtraStream {
    display: u8,
    rec: Recording,
    target: Target,
    tx: Sender<ExtraCmd>,
    wake: Arc<Notify>,
    stop: Arc<AtomicBool>,
}

impl ExtraStream {
    fn send(&self, cmd: ExtraCmd) {
        let _ = self.tx.send(cmd);
        self.wake.bump();
    }
}

impl Drop for ExtraStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.bump();
    }
}

#[allow(clippy::too_many_arguments)]
fn open_extra(session: &Arc<Session>, lp: &Arc<pw::Loop>, display: u8, size: (u32, u32), fps: u32, kbps: u32, software: bool, emit: Emit) -> Result<ExtraStream> {
    let n = display;
    let rec = session.record_virtual(false)?;
    session.start(&rec)?;
    let node = session.node(&rec, Duration::from_secs(5))?;
    let wake = Arc::new(Notify::default());
    let screen = Screen::open(lp, node, Some(size), fps, wake.clone())?;
    let size = capture::wait_ready(&screen, &wake, Duration::from_secs(5)).map_err(|e| anyhow!("{e:#}"))?;
    info!("display {n}: a virtual monitor at {}x{}", size.0, size.1);
    let target = Target { session: session.clone(), stream: rec.path.clone(), w: size.0, h: size.1 };
    let (tx, rx) = channel();
    let stop = Arc::new(AtomicBool::new(false));
    let (w2, s2) = (wake.clone(), stop.clone());
    std::thread::Builder::new()
        .name(format!("display {n}"))
        .spawn(move || run_extra(display, screen, &w2, rx, &s2, fps, kbps, software, &emit))?;
    Ok(ExtraStream { display, rec, target, tx, wake, stop })
}

#[allow(clippy::too_many_arguments)]
fn run_extra(display: u8, screen: Screen, wake: &Notify, rx: Receiver<ExtraCmd>, stop: &AtomicBool, fps: u32, mut kbps: u32, software: bool, emit: &Emit) {
    let n = display;
    let fps = fps.clamp(10, 60);
    let min_gap = Duration::from_micros(850_000 / fps as u64);
    let mut pic: Option<Picture> = None;
    let mut enc: Option<Encoder> = None;
    let mut enc_size = (0u32, 0u32);
    let (mut frame_id, mut acked) = (0u32, u32::MAX);
    let (mut want_key, mut dirty, mut refines) = (true, false, 0u32);
    let mut last_change = Instant::now();
    let mut last_encode = Instant::now() - Duration::from_secs(1);
    let mut sent_shapes: HashSet<u64> = HashSet::new();
    let mut shape: Option<CursorShape> = None;
    let mut last_cursor: Option<(u64, bool)> = None;
    while !stop.load(Ordering::Relaxed) {
        let seen = wake.seen();
        while let Ok(c) = rx.try_recv() {
            match c {
                ExtraCmd::Key => want_key = true,
                ExtraCmd::Ack(id) => acked = id,
                ExtraCmd::Bitrate(k) => {
                    kbps = k;
                    if let Some(e) = &mut enc {
                        e.set_bitrate(k);
                    }
                }
            }
        }
        if let Some(e) = screen.error() {
            warn!("display {n}: {e}");
            break;
        }
        if screen.has_frame() {
            dirty = true;
            last_change = Instant::now();
            refines = 0;
        }
        if let Some(p) = screen.take_pointer() {
            if let Some(s) = p.shape {
                shape = Some(s);
            }
            // Only while the pointer is over this display.
            match (p.here, &shape) {
                (true, Some(s)) => {
                    let id = shape_id(s);
                    if last_cursor != Some((id, p.visible)) {
                        let first = sent_shapes.insert(id);
                        emit(AgentEvent::Cursor { id, visible: p.visible, shape: first.then(|| s.clone()) });
                        last_cursor = Some((id, p.visible));
                    }
                }
                _ => last_cursor = None,
            }
        }
        let refine_due = !dirty && refine_after(refines).is_some_and(|d| last_change.elapsed() > d);
        // Up to 4 frames unacknowledged, so a slow link never queues seconds of video.
        let in_flight = frame_id.wrapping_sub(acked.wrapping_add(1));
        if !(dirty || want_key || refine_due) || ((in_flight as i32) >= 4 && !want_key) {
            wake.wait(seen, Duration::from_millis(if dirty || want_key { 4 } else { 50 }));
            continue;
        }
        let since = last_encode.elapsed();
        if since < min_gap && !want_key {
            wake.wait(seen, (min_gap - since).min(Duration::from_millis(4)));
            continue;
        }
        let refine = refine_due && !dirty;
        let size = screen.size().unwrap_or((0, 0));
        let p = pic.get_or_insert_with(|| Picture::new(size.0 as usize, size.1 as usize));
        screen.with_frame(|f| p.update(&f));
        if !p.is_valid() {
            // No picture yet: a frame wakes us.
            dirty = false;
            wake.wait(seen, Duration::from_millis(50));
            continue;
        }
        if enc_size != p.size() {
            enc = None;
            enc_size = p.size();
        }
        if enc.is_none() {
            match Encoder::new(p.w, p.h, kbps, fps, software) {
                Ok(e) => {
                    encode::log_choice(&format!("display {n}"), &e, p.w, p.h);
                    enc = Some(e);
                    want_key = true;
                }
                Err(e) => {
                    warn!("display {n}: no encoder: {e:#}");
                    break;
                }
            }
        }
        let e = enc.as_mut().unwrap();
        if refine {
            refines += 1;
            e.set_bitrate(kbps.saturating_mul(3));
        }
        let capture_us = now_us();
        let t0 = Instant::now();
        let result = e.encode(p, want_key);
        if refine {
            e.set_bitrate(kbps);
        }
        match result {
            Ok(Some((data, is_key))) => {
                want_key = false;
                dirty = false;
                last_encode = Instant::now();
                let mut flags = if is_key { video_flags::KEYFRAME } else { 0 };
                if refine {
                    flags |= video_flags::REFINE;
                }
                let header = VideoHeader {
                    frame_id,
                    flags,
                    codec: Codec::H264,
                    width: p.w as u16,
                    height: p.h as u16,
                    capture_us,
                    encode_us: t0.elapsed().as_micros() as u32,
                };
                frame_id = frame_id.wrapping_add(1);
                let mut buf = Vec::with_capacity(VideoHeader::LEN);
                header.write(&mut buf);
                let mut h = [0u8; VideoHeader::LEN];
                h.copy_from_slice(&buf);
                emit(AgentEvent::DisplayVideo { display, header: h, data });
            }
            Ok(None) => dirty = false,
            Err(err) => {
                warn!("display {n}: encode failed: {err:#}");
                enc = None;
            }
        }
    }
    info!("display {n}: stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_refinement() {
        assert_eq!(fit_size(1441, 901), (1440, 900));
        assert_eq!(fit_size(100, 100), (640, 480));
        assert_eq!(refine_after(0), Some(Duration::from_millis(120)));
        assert_eq!(refine_after(3), None);
        assert_eq!(refresh_for(120), 120);
        assert_eq!(refresh_for(60), 60);
    }
}
