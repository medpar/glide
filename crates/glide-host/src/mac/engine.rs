//! The Mac's media engine, in the host process: capture (ScreenCaptureKit),
//! encode (VideoToolbox, else OpenH264), pacing and refinement as on
//! Windows, plus the pointer, clipboard and sound. Input has its own thread.

use super::capture::{Frame, Setup, Stream};
use super::display::{self, Display};
use super::input::InputCmd;
use super::vt::{Kind, VtEncoder};
use super::{audio, clipboard, cursor, power, sys};
use crate::engine::{AgentCmd, AgentEvent, CmdSink, Pacer};
use crate::h264::SoftEncoder;
use anyhow::Result;
use glide_core::*;
use objc2_core_video::{
    CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub type Emit = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// What wakes the engine.
pub enum Ev {
    Cmd(AgentCmd),
    /// ScreenCaptureKit has a new frame, or the stream stopped.
    Frame,
    /// The screens or the lock state changed.
    Displays,
    /// The session side let go of the engine.
    Gone,
}

/// The session side's handle: input goes straight to the input thread, so a
/// keystroke never waits behind an encode; everything else to the engine.
pub struct Link {
    pub tx: Sender<Ev>,
    pub input: Sender<InputCmd>,
}

impl CmdSink for Link {
    fn send(&self, cmd: AgentCmd) {
        match cmd {
            AgentCmd::Input(e) => {
                let _ = self.input.send(InputCmd::Event(e));
            }
            other => {
                let _ = self.tx.send(Ev::Cmd(other));
            }
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.tx.send(Ev::Gone);
    }
}

enum Pipeline {
    Vt(VtEncoder),
    Soft(Box<Soft>),
}

/// OpenH264 and its I420 planes.
struct Soft {
    enc: SoftEncoder,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Pipeline {
    fn name(&self) -> String {
        match self {
            Pipeline::Vt(e) => e.name(),
            Pipeline::Soft(_) => "OpenH264 (software)".into(),
        }
    }
    fn codec(&self) -> Codec {
        match self {
            Pipeline::Vt(e) => e.codec,
            Pipeline::Soft(_) => Codec::H264,
        }
    }
    fn full_range(&self) -> bool {
        match self {
            Pipeline::Vt(e) => e.full_range,
            Pipeline::Soft(_) => false,
        }
    }
    /// What ScreenCaptureKit should deliver: NV12 as the encoder takes it.
    fn pixel_format(&self) -> u32 {
        if self.full_range() { kCVPixelFormatType_420YpCbCr8BiPlanarFullRange } else { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange }
    }
    fn set_bitrate(&mut self, kbps: u32) {
        match self {
            Pipeline::Vt(e) => e.set_bitrate(kbps),
            Pipeline::Soft(s) => s.enc.set_bitrate(kbps),
        }
    }
    fn encode(&mut self, frame: &Frame, at_us: u64, key: bool) -> Result<Option<(Vec<u8>, bool)>> {
        match self {
            Pipeline::Vt(e) => e.encode(frame.buffer(), at_us, key),
            Pipeline::Soft(s) => {
                let Soft { enc, y, u, v } = &mut **s;
                let (w, h) = (enc.width, enc.height);
                if !split_nv12(frame, w, h, y, u, v) {
                    anyhow::bail!("can't read the captured frame");
                }
                if key {
                    enc.force_keyframe();
                }
                let (data, k) = enc.encode(y, u, v, (w, w / 2, w / 2))?;
                Ok((!data.is_empty()).then_some((data, k)))
            }
        }
    }
}

/// The best encoder for a screen of `pixels` and the size it encodes: the
/// media engine with low-latency rate control (any codec the viewer takes),
/// then the media engine, then OpenH264 at a size it keeps up with.
fn build_pipeline(pixels: (u32, u32), target: Option<(u32, u32)>, codecs: &[Codec], fps: u32, kbps: u32, full_range: bool, software: bool) -> Result<(Pipeline, (u32, u32))> {
    if !software {
        let size = display::fit(pixels, target, false);
        let mut candidates = codecs.to_vec();
        if !candidates.contains(&Codec::H264) {
            candidates.push(Codec::H264);
        }
        for kind in [Kind::LowLatency, Kind::Hardware] {
            for &codec in &candidates {
                match VtEncoder::new(codec, kind, size.0, size.1, fps, kbps, full_range) {
                    Ok(e) => return Ok((Pipeline::Vt(e), size)),
                    Err(e) => info!("{e:#}"),
                }
            }
        }
    }
    let (w, h) = display::fit(pixels, target, true);
    let enc = SoftEncoder::new(w as usize, h as usize, kbps, fps as f32)?;
    let (w, h) = (w as usize, h as usize);
    Ok((Pipeline::Soft(Box::new(Soft { enc, y: vec![0; w * h], u: vec![128; w * h / 4], v: vec![128; w * h / 4] })), (w as u32, h as u32)))
}

/// NV12 (video range) to the I420 planes OpenH264 takes.
fn split_nv12(frame: &Frame, w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) -> bool {
    let buf = frame.buffer();
    // SAFETY: the buffer is locked while its planes are read, within their strides.
    unsafe {
        if CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return false;
        }
        let (py, pc) = (CVPixelBufferGetBaseAddressOfPlane(buf, 0) as *const u8, CVPixelBufferGetBaseAddressOfPlane(buf, 1) as *const u8);
        let (sy, sc) = (CVPixelBufferGetBytesPerRowOfPlane(buf, 0), CVPixelBufferGetBytesPerRowOfPlane(buf, 1));
        // A frame of another size (the screen just changed) is skipped.
        let fits = CVPixelBufferGetWidth(buf) >= w && CVPixelBufferGetHeight(buf) >= h;
        let ok = fits && !py.is_null() && !pc.is_null() && sy >= w && sc >= w;
        if ok {
            for row in 0..h {
                y[row * w..(row + 1) * w].copy_from_slice(std::slice::from_raw_parts(py.add(row * sy), w));
            }
            for row in 0..h / 2 {
                let line = std::slice::from_raw_parts(pc.add(row * sc), w);
                for (i, [cb, cr]) in line.as_chunks::<2>().0.iter().enumerate() {
                    u[row * w / 2 + i] = *cb;
                    v[row * w / 2 + i] = *cr;
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly);
        ok
    }
}

/// Once the picture stops changing, it is sent again with more detail a few
/// times, so text ends up as sharp as on the Mac itself (as on Windows).
fn refine_after(passes: u32) -> Option<Duration> {
    match passes {
        0 => Some(Duration::from_millis(120)),
        1 => Some(Duration::from_millis(400)),
        2 => Some(Duration::from_millis(1000)),
        _ => None,
    }
}

pub fn host_info(active: u32) -> HostInfo {
    HostInfo {
        name: sys::computer_name(),
        user: sys::user_name(),
        os: sys::os_name(),
        version: VERSION.into(),
        displays: display::infos(&display::list()),
        active_display: active,
        desktop: if sys::session_locked() { DesktopState::Locked } else { DesktopState::Normal },
    }
}

/// Why the screen can't be captured, for the service's status (permissions
/// are checked there first).
pub static PROBLEM: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn run(rx: Receiver<Ev>, tx: Sender<Ev>, emit: Emit, input: Sender<InputCmd>) -> Result<()> {
    // SAFETY: sets this thread's own scheduling class.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
    let _awake = power::Awake::new();
    let mut params: Option<StartParams> = None;
    let mut display_index = 0u32;
    // The viewer's window in pixels: the picture fits inside it.
    let mut target: Option<(u32, u32)> = None;
    let mut cap: Option<Stream> = None;
    let mut shown: Option<Display> = None;
    let mut size = (0u32, 0u32);
    let mut pipe: Option<Pipeline> = None;
    // The newest frame: encoded when it arrives, and again to refine it.
    let mut current: Option<Frame> = None;
    let mut pacer = Pacer::new(0);
    let mut frame_id = 0u32;
    let mut want_key = true;
    let mut dirty = false;
    let mut last_change = Instant::now();
    let mut refines = 0u32;
    let mut last_encode = Instant::now() - Duration::from_secs(1);
    let mut stats_at = Instant::now();
    let (mut s_frames, mut s_bytes, mut s_enc) = (0u32, 0usize, 0u64);
    let mut clipboard_mode = ClipboardMode::Bidirectional;
    let send_local = Arc::new(AtomicBool::new(true));
    let clip_emit = emit.clone();
    let sl = send_local.clone();
    let clipboard = clipboard::spawn(move |items| {
        if sl.load(Ordering::Relaxed) {
            clip_emit(AgentEvent::Clipboard(items));
        }
    });
    let cursor = cursor::spawn(emit.clone());
    let mut audio: Option<audio::AudioStream> = None;
    let mut allow_full_range = false;
    // A hardware encoder that keeps failing, or whose output the viewer
    // can't decode, is dropped for OpenH264 until the engine restarts.
    let mut software_only = std::env::var_os("GLIDE_SOFTWARE").is_some();
    let mut hw_failures: Vec<Instant> = Vec::new();
    let mut key_requests: Vec<Instant> = Vec::new();
    let mut lost_since: Option<Instant> = None;
    let mut retry_at = Instant::now();
    let mut pace_wait: Option<Duration> = None;
    let mut told_unlock = false;
    let watch_stop = Arc::new(AtomicBool::new(false));
    spawn_display_watch(watch_stop.clone(), tx.clone());

    loop {
        // ---- wait for a command or a frame ----
        let now = Instant::now();
        let wait = if let Some(d) = pace_wait.take() {
            d
        } else if params.is_none() {
            Duration::from_millis(500)
        } else if cap.is_none() {
            retry_at.saturating_duration_since(now)
        } else if current.is_none() {
            Duration::from_millis(100)
        } else if !pacer.may_send() {
            Duration::from_millis(3)
        } else if dirty || want_key {
            Duration::ZERO
        } else {
            match refine_after(refines) {
                Some(d) => d.saturating_sub(now.duration_since(last_change)).max(Duration::from_millis(1)),
                None => Duration::from_secs(1),
            }
        };
        let first = if wait.is_zero() {
            rx.try_recv().ok()
        } else {
            match rx.recv_timeout(wait) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        let mut stop = false;
        let mut restart = false;
        for ev in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            let cmd = match ev {
                Ev::Cmd(c) => c,
                Ev::Frame => continue,
                Ev::Gone => {
                    stop = true;
                    continue;
                }
                Ev::Displays => {
                    // The screen being shown changed size or went away: capture again.
                    let now_shown = display::list().get(display_index as usize).copied();
                    if shown.is_some() && now_shown.map(|d| (d.id, d.pixels, d.bounds.size.width as u32)) != shown.map(|d| (d.id, d.pixels, d.bounds.size.width as u32)) {
                        info!("the screen changed; capturing it again");
                        restart = true;
                    }
                    emit(AgentEvent::HostInfo(host_info(display_index)));
                    continue;
                }
            };
            match cmd {
                AgentCmd::Start(p) => {
                    audio = (p.sound == SoundMode::OnThisMac).then(|| audio::AudioStream::start(objc2_core_graphics::CGMainDisplayID(), emit.clone()));
                    pacer = Pacer::new(p.max_bitrate_kbps);
                    display_index = p.display.unwrap_or(0);
                    clipboard_mode = p.clipboard;
                    target = p.resolution;
                    params = Some(p);
                    restart = true;
                    let _ = cursor.send(cursor::CursorCmd::Reset);
                }
                AgentCmd::Input(e) => {
                    let _ = input.send(InputCmd::Event(e));
                }
                AgentCmd::Ack { id, at_us } => {
                    if let (Some(k), Some(p)) = (pacer.on_ack(id, at_us), &mut pipe) {
                        p.set_bitrate(k);
                    }
                }
                AgentCmd::ConfigureStream { resolution, scale_percent: _, max_fps, full_range } => {
                    let before = (target, allow_full_range, params.as_ref().map(|p| p.max_fps));
                    target = resolution;
                    allow_full_range = full_range;
                    if let Some(p) = &mut params
                        && max_fps > 0
                    {
                        p.max_fps = max_fps;
                    }
                    // A new size only matters when it changes the fitted picture.
                    let fits = |t: Option<(u32, u32)>| shown.map(|d| display::fit(d.pixels, t, matches!(pipe, Some(Pipeline::Soft(_)))));
                    let after = (target, allow_full_range, params.as_ref().map(|p| p.max_fps));
                    if before != after && (fits(before.0) != fits(target) || before.1 != after.1 || before.2 != after.2) {
                        restart = true;
                    }
                }
                AgentCmd::SetCapabilities { .. } => {}
                AgentCmd::RequestKeyframe => {
                    want_key = true;
                    if matches!(pipe, Some(Pipeline::Vt(_))) && !software_only {
                        key_requests.retain(|t| t.elapsed() < Duration::from_secs(10));
                        key_requests.push(Instant::now());
                        if key_requests.len() >= 8 {
                            key_requests.clear();
                            warn!("the viewer keeps failing to decode the hardware encoder's output; switching to software");
                            software_only = true;
                            restart = true;
                        }
                    }
                }
                AgentCmd::SelectDisplay(id) => {
                    if id != display_index {
                        display_index = id;
                        restart = true;
                    }
                }
                AgentCmd::SetResolution { id, width, height } => {
                    if id == display_index {
                        target = Some((width, height));
                        restart = true;
                    }
                }
                AgentCmd::RestoreResolution { id } => {
                    if id == display_index && target.is_some() {
                        target = None;
                        restart = true;
                    }
                }
                AgentCmd::Clipboard(items) => {
                    if clipboard_mode.to_remote()
                        && let Some(c) = &clipboard
                    {
                        c.set(items);
                    }
                }
                AgentCmd::SetClipboardMode(m) => clipboard_mode = m,
                AgentCmd::SetAudio(m) => {
                    if (m == SoundMode::OnThisMac) != audio.is_some() {
                        audio = (m == SoundMode::OnThisMac).then(|| audio::AudioStream::start(objc2_core_graphics::CGMainDisplayID(), emit.clone()));
                    }
                }
                AgentCmd::SetMaxBitrate(k) => pacer.max_kbps = k.max(1000),
                AgentCmd::SetPath(direct) => {
                    pacer.set_direct(direct);
                    if let Some(p) = &mut pipe {
                        p.set_bitrate(pacer.target_kbps);
                    }
                }
                AgentCmd::Unlock(_) => {
                    // A saved password isn't typed for people on a Mac: its lock
                    // screen is shown and takes the viewer's typing like any
                    // window, so they type the password themselves.
                    if !told_unlock {
                        info!("unlocking with a saved password isn't offered on a Mac");
                        told_unlock = true;
                    }
                }
                AgentCmd::OfferDevices { .. } => {
                    let no = || DeviceState::Unavailable("A Mac can't use them".into());
                    emit(AgentEvent::Devices { mic: no(), camera: no(), camera_format: None });
                }
                AgentCmd::ExtraDisplays(specs) => {
                    if !specs.is_empty() {
                        info!("extra displays aren't available from a Mac; showing its main screen only");
                    }
                }
                AgentCmd::SecureAttention
                | AgentCmd::Mic { .. }
                | AgentCmd::Camera { .. }
                | AgentCmd::InputOn { .. }
                | AgentCmd::DisplayAck { .. }
                | AgentCmd::DisplayKeyframe(_) => {}
                AgentCmd::Shutdown => stop = true,
            }
        }
        send_local.store(clipboard_mode.to_local(), Ordering::Relaxed);
        if stop {
            break;
        }
        if restart {
            cap = None;
            pipe = None;
            current = None;
            want_key = true;
            retry_at = Instant::now();
        }
        let Some(p) = params.clone() else { continue };
        let fps = (p.max_fps as u32).clamp(10, 120);
        pacer.set_fps(fps);

        // ---- capture and encoder ----
        if cap.is_none() {
            if Instant::now() < retry_at {
                continue;
            }
            let list = display::list();
            let Some(d) = list.get(display_index as usize).or(list.first()).copied() else {
                if lost_since.is_none() {
                    warn!("no screen to capture");
                    lost_since = Some(Instant::now());
                }
                retry_at = Instant::now() + Duration::from_secs(1);
                continue;
            };
            let (pl, sz) = match build_pipeline(d.pixels, target, &p.codecs, fps, pacer.target_kbps, allow_full_range, software_only) {
                Ok(v) => v,
                Err(e) => {
                    warn!("no encoder: {e:#}");
                    emit(AgentEvent::Exited(format!("encoder: {e}")));
                    return Ok(());
                }
            };
            let wake = tx.clone();
            match Stream::video(&Setup { display: d.id, size: sz, fps, format: pl.pixel_format() }, move || {
                let _ = wake.send(Ev::Frame);
            }) {
                Ok(s) => {
                    info!(
                        "capturing screen {} ({}x{} px, {}x{} pt) at {}x{}, {} fps; encoder: {}{}",
                        d.id,
                        d.pixels.0,
                        d.pixels.1,
                        d.bounds.size.width,
                        d.bounds.size.height,
                        sz.0,
                        sz.1,
                        fps,
                        pl.name(),
                        if pl.full_range() { " [full-range]" } else { "" }
                    );
                    let _ = input.send(InputCmd::Rect(d.bounds));
                    let _ = cursor.send(cursor::CursorCmd::Scale(sz.0 as f64 / d.bounds.size.width.max(1.0)));
                    emit(AgentEvent::HostInfo(host_info(display_index)));
                    *PROBLEM.lock().unwrap() = None;
                    cap = Some(s);
                    pipe = Some(pl);
                    shown = Some(d);
                    size = sz;
                    want_key = true;
                    lost_since = None;
                }
                Err(e) => {
                    if lost_since.is_none() {
                        warn!("capture unavailable: {e:#}");
                        lost_since = Some(Instant::now());
                    }
                    *PROBLEM.lock().unwrap() = Some(format!("This Mac's screen can't be captured: {e:#}"));
                    retry_at = Instant::now() + Duration::from_secs(1);
                    continue;
                }
            }
        }

        // ---- the newest frame ----
        let c = cap.as_ref().unwrap();
        if let Some(why) = c.stopped() {
            warn!("capture stopped: {why}");
            cap = None;
            pipe = None;
            current = None;
            want_key = true;
            retry_at = Instant::now() + Duration::from_millis(500);
            continue;
        }
        if let Some(f) = c.take() {
            current = Some(f);
            dirty = true;
            last_change = Instant::now();
            refines = 0;
        }
        let Some(frame) = &current else { continue };

        // ---- encode ----
        let now = Instant::now();
        let refine_due = !dirty && refine_after(refines).is_some_and(|d| now.duration_since(last_change) > d);
        if !(dirty || want_key || refine_due) || !pacer.may_send() {
            continue;
        }
        // 85% of the frame interval tolerates a millisecond of jitter without
        // ever dropping below the viewer's frame rate.
        let min_gap = Duration::from_micros(850_000 / fps as u64);
        let since_encode = now.duration_since(last_encode);
        if since_encode < min_gap && !want_key {
            pace_wait = Some((min_gap - since_encode).min(Duration::from_millis(4)));
            continue;
        }
        let refine = refine_due && !dirty;
        let pl = pipe.as_mut().unwrap();
        // Still-screen passes get far more bits, so text sharpens within 120 ms.
        let refine_kbps = if pacer.direct {
            (pacer.target_kbps.saturating_mul(2)).clamp(50_000, 150_000)
        } else {
            (pacer.target_kbps.saturating_mul(4)).min(pacer.max_kbps.saturating_mul(2))
        };
        let bumped = refine && refine_kbps > pacer.target_kbps;
        if refine {
            refines += 1;
            if bumped {
                pl.set_bitrate(refine_kbps);
            }
        }
        let capture_us = now_us();
        let t0 = Instant::now();
        let key = want_key;
        let result = pl.encode(frame, capture_us, key);
        if bumped {
            pl.set_bitrate(pacer.target_kbps);
        }
        match result {
            Ok(Some((data, is_key))) => {
                want_key = false;
                dirty = false;
                last_encode = now;
                let encode_us = t0.elapsed().as_micros() as u32;
                let mut flags = if is_key { video_flags::KEYFRAME } else { 0 };
                if refine {
                    flags |= video_flags::REFINE;
                }
                if pl.full_range() {
                    flags |= video_flags::FULL_RANGE;
                }
                let header = VideoHeader { frame_id, flags, codec: pl.codec(), width: size.0 as u16, height: size.1 as u16, capture_us, encode_us };
                pacer.on_sent(frame_id, now_us(), data.len());
                frame_id = frame_id.wrapping_add(1);
                s_frames += 1;
                s_bytes += data.len();
                s_enc += encode_us as u64;
                emit(AgentEvent::video(&header, data));
            }
            // The encoder skipped it; tried again a frame later.
            Ok(None) => pace_wait = Some(min_gap),
            Err(e) => {
                warn!("encode failed: {e:#}");
                if matches!(pipe, Some(Pipeline::Vt(_))) {
                    hw_failures.retain(|t| t.elapsed() < Duration::from_secs(60));
                    hw_failures.push(Instant::now());
                    if hw_failures.len() >= 3 && !software_only {
                        warn!("the hardware encoder keeps failing; switching to software");
                        software_only = true;
                    }
                }
                cap = None;
                pipe = None;
                current = None;
                want_key = true;
                continue;
            }
        }
        if stats_at.elapsed() >= Duration::from_secs(1) {
            let secs = stats_at.elapsed().as_secs_f32();
            emit(AgentEvent::Stats(HostStats {
                fps: s_frames as f32 / secs,
                bitrate_kbps: (s_bytes as f32 * 8.0 / 1000.0 / secs) as u32,
                target_kbps: pacer.target_kbps,
                encode_ms: if s_frames > 0 { s_enc as f32 / s_frames as f32 / 1000.0 } else { 0.0 },
                encoder: pipe.as_ref().map(|p| p.name()).unwrap_or_default(),
                width: size.0,
                height: size.1,
            }));
            stats_at = Instant::now();
            (s_frames, s_bytes, s_enc) = (0, 0, 0);
        }
    }
    watch_stop.store(true, Ordering::Relaxed);
    let _ = input.send(InputCmd::Stop);
    Ok(())
}

/// Watches the screens and the lock state on a background thread, and tells
/// the engine when either changes.
fn spawn_display_watch(stop: Arc<AtomicBool>, tx: Sender<Ev>) {
    let _ = std::thread::Builder::new().name("display-watch".into()).spawn(move || {
        let mut last = (display::list(), sys::session_locked());
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(500));
            let now = (display::list(), sys::session_locked());
            if now != last {
                last = now;
                if tx.send(Ev::Displays).is_err() {
                    return;
                }
            }
        }
    });
}
