//! The Windows media engine: capture, convert, encode, inject input, sync the
//! clipboard. Runs inside the agent process (or in-process with --console).

use super::capture::{Capturer, Converter, Grab, Readback};
use super::clipboard::Clipboard;
use super::input::Injector;
use super::mft::MfEncoder;
use super::{cursor, desktop, display};
use crate::engine::{AgentCmd, AgentEvent, Pacer};
use crate::h264::{SoftEncoder, bgra_to_i420};
use anyhow::Result;
use glide_core::*;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub type Emit = Arc<dyn Fn(AgentEvent) + Send + Sync>;

enum Pipeline {
    Hw { conv: Converter, enc: MfEncoder },
    Sw { readback: Readback, enc: SoftEncoder, y: Vec<u8>, u: Vec<u8>, v: Vec<u8> },
}

impl Pipeline {
    fn name(&self) -> String {
        match self {
            Pipeline::Hw { enc, .. } => format!("{} ({:?})", enc.name, enc.codec),
            Pipeline::Sw { .. } => "OpenH264 (software)".into(),
        }
    }
    /// The frame rate the encoder was set up for (`asked` unless it refused).
    fn fps(&self, asked: u32) -> u32 {
        match self {
            Pipeline::Hw { enc, .. } => enc.fps,
            Pipeline::Sw { .. } => asked,
        }
    }
    fn codec(&self) -> Codec {
        match self {
            Pipeline::Hw { enc, .. } => enc.codec,
            Pipeline::Sw { .. } => Codec::H264,
        }
    }
    fn full_range(&self) -> bool {
        match self {
            Pipeline::Hw { enc, .. } => enc.full_range,
            Pipeline::Sw { .. } => false,
        }
    }
    fn ten_bit(&self) -> bool {
        match self {
            Pipeline::Hw { enc, .. } => enc.ten_bit,
            Pipeline::Sw { .. } => false,
        }
    }
    fn describe(&self) -> String {
        let mut tags = Vec::new();
        if self.ten_bit() {
            tags.push("10-bit");
        }
        if self.full_range() {
            tags.push("full-range");
        }
        if tags.is_empty() {
            self.name()
        } else {
            format!("{} [{}]", self.name(), tags.join(", "))
        }
    }
    fn set_bitrate(&mut self, kbps: u32) {
        match self {
            Pipeline::Hw { enc, .. } => enc.set_bitrate(kbps),
            Pipeline::Sw { enc, .. } => enc.set_bitrate(kbps),
        }
    }
}

fn build_pipeline(cap: &Capturer, codecs: &[Codec], fps: u32, kbps: u32, full_range: bool, allow_ten_bit: bool, software: bool) -> Result<Pipeline> {
    let (w, h) = (cap.width & !1, cap.height & !1);
    if !software && std::env::var_os("GLIDE_SOFTWARE").is_none() {
        let mut candidates: Vec<(Codec, bool)> = Vec::new();
        for &c in codecs {
            if c == Codec::Hevc && allow_ten_bit {
                candidates.push((Codec::Hevc, true));
            }
            candidates.push((c, false));
        }
        if !candidates.iter().any(|&(c, _)| c == Codec::H264) {
            candidates.push((Codec::H264, false));
        }
        for (codec, ten_bit) in candidates {
            // Open the hardware encoder first so we know its accepted fps and
            // colour range, then configure the GPU converter to match exactly.
            let made = MfEncoder::new(&cap.device, codec, w, h, fps, kbps, full_range, ten_bit).or_else(|e| {
                if fps <= 60 {
                    return Err(e);
                }
                info!("hardware {codec:?}{} encoder at {fps} fps: {e:#}; trying 60", if ten_bit { " 10-bit" } else { "" });
                MfEncoder::new(&cap.device, codec, w, h, 60, kbps, full_range, ten_bit)
            });
            match made {
                Ok(enc) => match Converter::new(&cap.device, &cap.context, &cap.frame, cap.width, cap.height, w, h, enc.fps, enc.full_range, enc.ten_bit) {
                    Ok(conv) => return Ok(Pipeline::Hw { conv, enc }),
                    Err(e) => {
                        info!("GPU {} conversion unavailable: {e:#}", if enc.ten_bit { "P010" } else { "NV12" });
                        if !enc.ten_bit {
                            break;
                        }
                    }
                },
                Err(e) => info!("no hardware {codec:?}{} encoder: {e:#}", if ten_bit { " 10-bit" } else { "" }),
            }
        }
    }
    let enc = SoftEncoder::new(w as usize, h as usize, kbps, fps as f32)?;
    Ok(Pipeline::Sw {
        readback: Readback::new(&cap.device, cap.width, cap.height)?,
        enc,
        y: vec![0; (w * h) as usize],
        u: vec![128; (w * h / 4) as usize],
        v: vec![128; (w * h / 4) as usize],
    })
}

fn encode(p: &mut Pipeline, cap: &Capturer, key: bool) -> Result<Option<(Vec<u8>, bool)>> {
    match p {
        Pipeline::Hw { conv, enc } => {
            let nv12 = conv.convert()?;
            enc.encode(&nv12, key)
        }
        Pipeline::Sw { readback, enc, y, u, v } => {
            let (w, h) = (enc.width, enc.height);
            readback.read(&cap.context, &cap.frame, |bgra, pitch| bgra_to_i420(bgra, pitch, w, h, y, u, v))?;
            if key {
                enc.force_keyframe();
            }
            let (data, k) = enc.encode(y, u, v, (w, w / 2, w / 2))?;
            Ok((!data.is_empty()).then_some((data, k)))
        }
    }
}

pub fn host_info() -> HostInfo {
    let session = desktop::current_session();
    let os = os_name();
    HostInfo {
        name: crate::server::host_name(),
        user: desktop::session_user(session),
        os,
        version: VERSION.into(),
        displays: super::capture::display_infos(),
        active_display: 0,
        desktop: desktop::state(),
    }
}

/// Windows' build number (22000 and later is Windows 11).
pub fn os_build() -> u32 {
    use windows::Win32::System::Registry::*;
    use windows::core::w;
    let mut buf = [0u16; 32];
    let mut size = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
        .is_ok()
    };
    if !ok {
        return 0;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf16_lossy(&buf[..len]).trim().parse().unwrap_or(0)
}

pub fn os_name() -> String {
    use windows::Win32::System::Registry::*;
    use windows::core::w;
    let read = |name: windows::core::PCWSTR| -> Option<String> {
        let mut buf = [0u16; 128];
        let mut size = (buf.len() * 2) as u32;
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
                name,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut size),
            )
            .ok()
            .ok()?;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        Some(String::from_utf16_lossy(&buf[..len]))
    };
    let product = read(w!("ProductName")).unwrap_or_else(|| "Windows".into());
    let build: u32 = read(w!("CurrentBuildNumber")).and_then(|b| b.parse().ok()).unwrap_or(0);
    // ProductName still says "Windows 10" on Windows 11.
    let product = if build >= 22000 { product.replace("Windows 10", "Windows 11") } else { product };
    match read(w!("DisplayVersion")) {
        Some(v) => format!("{product} {v}"),
        None => product,
    }
}

/// The input thread's queue, shared with the pipe reader so key presses and
/// mouse moves go straight to the injector instead of waiting for the capture
/// loop, which can sit in a grab for up to 12 ms while the screen is still.
static INPUT: std::sync::Mutex<Option<Sender<InputCmd>>> = std::sync::Mutex::new(None);

/// Hands an input event straight to the input thread. False while it isn't
/// running yet; the event then goes through the capture loop.
pub fn send_input_direct(e: &InputEvent) -> bool {
    INPUT.lock().unwrap().as_ref().is_some_and(|tx| tx.send(InputCmd::Event(e.clone())).is_ok())
}

/// Input runs on its own high-priority thread so a slow encode never delays a keystroke.
fn spawn_input(rect: windows::Win32::Foundation::RECT) -> Sender<InputCmd> {
    let (tx, rx) = channel::<InputCmd>();
    std::thread::Builder::new()
        .name("input".into())
        .spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Threading::SetThreadPriority(
                    windows::Win32::System::Threading::GetCurrentThread(),
                    windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
                );
            }
            desktop::attach_input_desktop();
            let mut inj = Injector::new(rect);
            let mut pending: Option<InputCmd> = None;
            loop {
                let cmd = match pending.take() {
                    Some(c) => c,
                    None => match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    },
                };
                // Coalesce consecutive queued MouseMove events so dragging never lags behind.
                if let InputCmd::Event(InputEvent::MouseMove { .. }) = &cmd {
                    let mut latest = cmd;
                    while let Ok(next) = rx.try_recv() {
                        if matches!(next, InputCmd::Event(InputEvent::MouseMove { .. })) {
                            latest = next;
                        } else {
                            pending = Some(next);
                            break;
                        }
                    }
                    if let InputCmd::Event(e) = latest {
                        inj.handle(e);
                    }
                    continue;
                }
                match cmd {
                    InputCmd::Event(e) => inj.handle(e),
                    InputCmd::On(r, e) => {
                        let main = inj.rect();
                        inj.set_rect(r);
                        inj.handle(e);
                        inj.set_rect(main);
                    }
                    InputCmd::Rect(r) => inj.set_rect(r),
                    InputCmd::Unlock(secret) => {
                        desktop::attach_input_desktop();
                        info!("unlock: desktop {:?} ({:?})", desktop::state(), desktop::input_desktop_name());
                        // Locked, or the sign-in screen after a restart: the same steps.
                        let signing_in = || matches!(desktop::state(), DesktopState::Locked | DesktopState::SignedOut);
                        if signing_in() {
                            // The service has just sent Ctrl+Alt+Del. Ctrl also lifts the
                            // lock curtain where Ctrl+Alt+Del isn't required.
                            std::thread::sleep(Duration::from_millis(1200));
                            desktop::attach_input_desktop();
                            inj.tap(0x1D);
                            std::thread::sleep(Duration::from_millis(700));
                            desktop::attach_input_desktop();
                            info!("unlock: typing on {:?}", desktop::input_desktop_name());
                            inj.type_keys(&secret);
                            // A Windows Hello PIN signs in by itself: press Enter only if
                            // still locked, so it never lands in an app on the desktop.
                            std::thread::sleep(Duration::from_millis(900));
                            if signing_in() {
                                desktop::attach_input_desktop();
                                inj.tap(0x1C);
                            }
                            std::thread::sleep(Duration::from_millis(3000));
                            info!("unlock: desktop now {:?}", desktop::state());
                        }
                    }
                    InputCmd::Stop => {
                        inj.release_all();
                        break;
                    }
                }
            }
        })
        .ok();
    tx
}

enum InputCmd {
    Event(InputEvent),
    /// An event on another screen of the PC, in that screen's coordinates.
    On(windows::Win32::Foundation::RECT, InputEvent),
    Rect(windows::Win32::Foundation::RECT),
    Unlock(String),
    Stop,
}

/// Once the picture stops changing, it is sent again with more detail a few
/// times, so text ends up as sharp as on the PC itself.
fn refine_after(passes: u32) -> Option<Duration> {
    match passes {
        0 => Some(Duration::from_millis(120)),
        1 => Some(Duration::from_millis(400)),
        2 => Some(Duration::from_millis(1000)),
        _ => None,
    }
}

/// Where the picture comes from after fitting the PC to the Mac's screen.
#[derive(PartialEq)]
enum Fit {
    /// A virtual monitor of exactly that size; the PC's own screens are off.
    Virtual,
    /// The PC's own screen, switched to the closest mode of the same shape.
    Own,
}

fn fit_size(w: u32, h: u32) -> (u32, u32) {
    (w.clamp(640, 7680) & !1, h.clamp(480, 4320) & !1)
}

/// The virtual monitor's refresh rate for a viewer that shows `max_fps`:
/// 120 Hz for a ProMotion Mac, 60 Hz otherwise.
fn refresh_for(max_fps: u8) -> u32 {
    if max_fps > 60 { 120 } else { 60 }
}

fn fit_to(w: u32, h: u32, display_id: u32, hz: u32, scale_percent: u32) -> Fit {
    let (w, h) = fit_size(w, h);
    // Changing displays needs the desktop in front (the lock screen's too).
    desktop::attach_input_desktop();
    if super::vdisplay::installed() {
        let extras = EXTRAS.lock().unwrap().clone();
        match super::vdisplay::show_with(w, h, hz, scale_percent, &extras) {
            Ok((_, names)) => {
                *EXTRA_NAMES.lock().unwrap() = names;
                return Fit::Virtual;
            }
            Err(e) => warn!("virtual display: {e:#}"),
        }
    }
    EXTRA_NAMES.lock().unwrap().clear();
    if let Some(d) = super::capture::outputs().ok().and_then(|l| l.into_iter().nth(display_id as usize)) {
        let name = String::from_utf16_lossy(&d.desc.DeviceName).trim_end_matches('\0').to_string();
        display::set_resolution(&name, w, h);
    }
    Fit::Own
}

pub fn run(cmds: Receiver<AgentCmd>, emit: Emit) -> Result<()> {
    let mut mm_task = 0u32;
    let mm_handle = unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        windows::Win32::Media::timeBeginPeriod(1);
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
        // MMCSS "Games" gives the capture/encode thread real-time multimedia scheduling
        // so corporate background tasks (AV, indexing, Teams) never stall frames.
        let h = windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(windows::core::w!("Games"), &mut mm_task).ok();
        if h.is_none() {
            let _ = windows::Win32::System::Threading::SetThreadPriority(
                windows::Win32::System::Threading::GetCurrentThread(),
                windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
            );
        }
        h
    };
    desktop::attach_input_desktop();
    desktop::keep_awake(true);
    let result = run_inner(cmds, emit);
    desktop::keep_awake(false);
    if let Some(h) = mm_handle {
        unsafe {
            let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(h);
        }
    }
    unsafe {
        windows::Win32::Media::timeEndPeriod(1);
    }
    // The virtual display stays on for a moment in case the Mac reconnects;
    // the service switches it off (AgentBackend::session_ended).
    display::restore(None);
    result
}

fn run_inner(cmds: Receiver<AgentCmd>, emit: Emit) -> Result<()> {
    let mut params: Option<StartParams> = None;
    let mut display_id = 0u32;
    let mut cap: Option<Capturer> = None;
    let mut pipe: Option<Pipeline> = None;
    let mut pacer = Pacer::new(0);
    let mut frame_id = 0u32;
    let mut want_key = true;
    let mut dirty = false;
    let mut last_change = Instant::now();
    let mut refines = 0u32;
    let mut last_encode = Instant::now() - Duration::from_secs(1);
    let mut sent_shapes: HashSet<u64> = HashSet::new();
    let mut last_cursor: Option<(u64, bool)> = None;
    let watch_stop = Arc::new(AtomicBool::new(false));
    let watch_display = Arc::new(AtomicU32::new(0));
    spawn_display_watch(watch_stop.clone(), watch_display.clone(), emit.clone());
    let mut stats_at = Instant::now();
    let (mut s_frames, mut s_bytes, mut s_enc) = (0u32, 0usize, 0u64);
    let mut clipboard_mode = ClipboardMode::Bidirectional;
    let clip_mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let clip_emit = emit.clone();
    let cm = clip_mode.clone();
    let clipboard: Option<Clipboard> = super::clipboard::spawn(move |items| {
        if cm.load(std::sync::atomic::Ordering::Relaxed) & 2 == 0 {
            clip_emit(AgentEvent::Clipboard(items));
        }
    });
    // Ctrl pressed three times on the PC's own keyboard ends the session.
    let ended = emit.clone();
    let _local_keys = super::localkeys::spawn(move || ended(AgentEvent::EndedAtPc));
    let mut input: Option<Sender<InputCmd>> = None;
    // An unlock that arrives before the first frame waits for the input thread.
    let mut pending_unlock: Option<String> = None;
    let mut virtual_on = false;
    // Size, refresh rate, and DPI scale the virtual display was last set to.
    let mut fitted: Option<(u32, u32)> = None;
    let mut fitted_hz = 60u32;
    let mut desired_scale = 100u32;
    let mut allow_full_range = false;
    let mut allow_ten_bit = false;
    let mut no_ten_bit = false;
    let mut sw_no_hw = false;
    // Re-fits of the virtual display for the size last fitted.
    let mut refit_for: Option<(u32, u32)> = None;
    let mut refits: Vec<Instant> = Vec::new();
    let mut headless_tried = false;
    let mut lost_since: Option<Instant> = None;
    let mut audio: Option<super::audio::AudioStream> = None;
    // A hardware encoder that keeps failing (driver trouble) is dropped in
    // favour of the software one until the agent restarts.
    let mut hw_failures: Vec<Instant> = Vec::new();
    let mut software_only = false;
    // The viewer asks for a keyframe when it cannot decode. If it keeps asking
    // while the hardware encoder is in use, its output is not decodable there.
    let mut key_requests: Vec<Instant> = Vec::new();
    // Sub-frame wait when dirty arrived slightly ahead of the pacing floor
    // (avoids 100% CPU busy-spinning while still waking immediately on commands).
    let mut pace_wait: Option<Duration> = None;
    let mut extra_streams: Vec<ExtraStream> = Vec::new();

    loop {
        // ---- commands ----
        let wait = if let Some(d) = pace_wait.take() {
            d
        } else if params.is_none() {
            Duration::from_millis(500)
        } else if cap.is_some() && !pacer.may_send() {
            Duration::from_millis(3)
        } else {
            Duration::ZERO
        };
        let first = if wait.is_zero() {
            cmds.try_recv().ok()
        } else {
            match cmds.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        let mut stop = false;
        for cmd in first.into_iter().chain(std::iter::from_fn(|| cmds.try_recv().ok())) {
            match cmd {
                AgentCmd::Start(p) => {
                    audio = (p.sound == SoundMode::OnThisMac).then(|| super::audio::AudioStream::start(emit.clone()));
                    pacer = Pacer::new(p.max_bitrate_kbps);
                    display_id = p.display.unwrap_or(0);
                    clipboard_mode = p.clipboard;
                    match p.resolution {
                        Some((w, h)) => {
                            let hz = refresh_for(p.max_fps);
                            virtual_on = fit_to(w, h, display_id, hz, desired_scale) == Fit::Virtual;
                            fitted = virtual_on.then(|| fit_size(w, h));
                            fitted_hz = hz;
                            if virtual_on {
                                display_id = 0;
                            }
                        }
                        None if super::vdisplay::is_on() => {
                            super::vdisplay::hide();
                            virtual_on = false;
                        }
                        None => {}
                    }
                    watch_display.store(display_id, Ordering::Relaxed);
                    params = Some(p);
                    cap = None;
                    pipe = None;
                    want_key = true;
                    sent_shapes.clear();
                    last_cursor = None;
                }
                AgentCmd::Input(e) => {
                    if let Some(tx) = &input {
                        let _ = tx.send(InputCmd::Event(e));
                    }
                }
                AgentCmd::Ack { id, at_us } => {
                    if let Some(k) = pacer.on_ack(id, at_us) {
                        if let Some(p) = &mut pipe {
                            p.set_bitrate(k);
                        }
                        for x in &extra_streams {
                            let _ = x.tx.send(ExtraCmd::Bitrate(k));
                        }
                    }
                }
                AgentCmd::ExtraDisplays(specs) => {
                    let extras: Vec<super::vdisplay::Extra> = specs
                        .iter()
                        .take(3)
                        .map(|d| {
                            let (w, h) = fit_size(d.width, d.height);
                            super::vdisplay::Extra { w, h, hz: if d.hz > 60 { 120 } else { 60 }, scale_percent: d.scale_percent.clamp(100, 300), x: d.x, y: d.y }
                        })
                        .collect();
                    let changed = *EXTRAS.lock().unwrap() != extras;
                    info!("extra displays: {}", extras.iter().map(|e| format!("{}x{} at {},{}", e.w, e.h, e.x, e.y)).collect::<Vec<_>>().join(", "));
                    *EXTRAS.lock().unwrap() = extras;
                    match fitted {
                        Some((w, h)) if virtual_on && changed => {
                            extra_streams.clear();
                            if fit_to(w, h, 0, fitted_hz, desired_scale) != Fit::Virtual {
                                virtual_on = false;
                                fitted = None;
                            }
                            cap = None;
                            pipe = None;
                            want_key = true;
                        }
                        Some(_) if virtual_on => {}
                        _ => info!("extra displays wait for the virtual display"),
                    }
                }
                AgentCmd::InputOn { display, event } => {
                    let r = extra_streams.iter().find(|x| x.display == display).and_then(|x| *x.rect.lock().unwrap());
                    if let (Some(r), Some(tx)) = (r, &input) {
                        let _ = tx.send(InputCmd::On(r, event));
                    }
                }
                AgentCmd::DisplayAck { display, id } => {
                    if let Some(x) = extra_streams.iter().find(|x| x.display == display) {
                        let _ = x.tx.send(ExtraCmd::Ack(id));
                    }
                }
                AgentCmd::DisplayKeyframe(display) => {
                    if let Some(x) = extra_streams.iter().find(|x| x.display == display) {
                        let _ = x.tx.send(ExtraCmd::Key);
                    }
                }
                AgentCmd::ConfigureStream { resolution, scale_percent, max_fps, full_range } => {
                    let prev_scale = desired_scale;
                    let prev_full = allow_full_range;
                    let mut resolution = resolution;
                    if scale_percent >= 100 {
                        desired_scale = scale_percent.clamp(100, 300);
                    }
                    if sw_no_hw && desired_scale > 100 {
                        if let Some((w, h)) = resolution {
                            if w as u64 * h as u64 > 1920 * 1200 {
                                let factor = (desired_scale as f64 / 100.0).max(1.0);
                                resolution = Some((((w as f64 / factor).round() as u32 + 1) & !1, ((h as f64 / factor).round() as u32 + 1) & !1));
                                desired_scale = 100;
                            }
                        }
                    }
                    allow_full_range = full_range;
                    let mut fps_changed = false;
                    if max_fps > 0 {
                        if let Some(p) = &mut params {
                            if p.max_fps != max_fps {
                                p.max_fps = max_fps;
                                fps_changed = true;
                            }
                        }
                    }
                    // If Start hasn't arrived yet, Start will apply these immediately.
                    let Some(p) = params.as_ref() else { continue };
                    let hz = refresh_for(p.max_fps);
                    let mut display_changed = false;
                    if let Some((w, h)) = resolution {
                        let size = fit_size(w, h);
                        let same_mode = virtual_on
                            && fitted == Some(size)
                            && fitted_hz == hz
                            && cap.as_ref().map_or(true, |c| (c.width, c.height) == size);
                        if !same_mode {
                            let on = fit_to(w, h, if virtual_on { 0 } else { display_id }, hz, desired_scale) == Fit::Virtual;
                            fitted = on.then_some(size);
                            fitted_hz = hz;
                            if on || virtual_on {
                                virtual_on = on;
                                display_id = 0;
                                watch_display.store(display_id, Ordering::Relaxed);
                                cap = None;
                                pipe = None;
                                want_key = true;
                                display_changed = true;
                            }
                        } else if desired_scale != prev_scale {
                            super::vdisplay::set_active_scale(desired_scale);
                        }
                    } else if virtual_on && desired_scale != prev_scale {
                        super::vdisplay::set_active_scale(desired_scale);
                    }
                    if !display_changed && (fps_changed || allow_full_range != prev_full) {
                        pipe = None;
                        want_key = true;
                    }
                }
                AgentCmd::SetCapabilities { ten_bit } => {
                    if allow_ten_bit != ten_bit {
                        allow_ten_bit = ten_bit;
                        if pipe.is_some() {
                            pipe = None;
                            want_key = true;
                        }
                    }
                }
                AgentCmd::RequestKeyframe => {
                    want_key = true;
                    if matches!(pipe, Some(Pipeline::Hw { .. })) && !software_only {
                        key_requests.retain(|t| t.elapsed() < Duration::from_secs(10));
                        key_requests.push(Instant::now());
                        if key_requests.len() >= 8 {
                            key_requests.clear();
                            if pipe.as_ref().is_some_and(Pipeline::ten_bit) && !no_ten_bit {
                                warn!("the viewer keeps failing to decode 10-bit HEVC; stepping down to 8-bit hardware");
                                no_ten_bit = true;
                            } else {
                                warn!("the viewer keeps failing to decode the hardware encoder's output; switching to software");
                                software_only = true;
                            }
                            cap = None;
                            pipe = None;
                        }
                    }
                }
                AgentCmd::SelectDisplay(id) => {
                    // The virtual monitor is the only screen while it is on.
                    if id != display_id && !virtual_on {
                        display_id = id;
                        watch_display.store(display_id, Ordering::Relaxed);
                        cap = None;
                        pipe = None;
                        want_key = true;
                    }
                }
                AgentCmd::SetResolution { id, width, height } => {
                    let size = fit_size(width, height);
                    let hz = params.as_ref().map_or(60, |p| refresh_for(p.max_fps));
                    if virtual_on && fitted == Some(size) && fitted_hz == hz && cap.as_ref().map_or(true, |c| (c.width, c.height) == size) {
                        continue;
                    }
                    let on = fit_to(width, height, if virtual_on { 0 } else { id }, hz, desired_scale) == Fit::Virtual;
                    fitted = on.then_some(size);
                    fitted_hz = hz;
                    if on || virtual_on {
                        virtual_on = on;
                        display_id = 0;
                        watch_display.store(display_id, Ordering::Relaxed);
                        cap = None;
                        pipe = None;
                        want_key = true;
                    }
                }
                AgentCmd::RestoreResolution { id } => {
                    if virtual_on {
                        super::vdisplay::hide();
                        virtual_on = false;
                        fitted = None;
                        display_id = 0;
                        cap = None;
                        pipe = None;
                        want_key = true;
                    } else if let Some(d) = super::capture::outputs().ok().and_then(|l| l.into_iter().nth(id as usize)) {
                        let name = String::from_utf16_lossy(&d.desc.DeviceName).trim_end_matches('\0').to_string();
                        display::restore(Some(&name));
                    }
                }
                AgentCmd::Clipboard(items) => {
                    if clipboard_mode.to_remote() {
                        if let Some(c) = &clipboard {
                            c.set(items);
                        }
                    }
                }
                AgentCmd::SetClipboardMode(m) => clipboard_mode = m,
                AgentCmd::SetAudio(m) => {
                    if (m == SoundMode::OnThisMac) != audio.is_some() {
                        audio = (m == SoundMode::OnThisMac).then(|| super::audio::AudioStream::start(emit.clone()));
                    }
                }
                AgentCmd::SetMaxBitrate(k) => pacer.max_kbps = k.max(1000),
                AgentCmd::SetPath(direct) => {
                    pacer.set_direct(direct);
                    if let Some(p) = &mut pipe {
                        p.set_bitrate(pacer.target_kbps);
                    }
                }
                AgentCmd::Unlock(secret) => match &input {
                    Some(tx) => {
                        let _ = tx.send(InputCmd::Unlock(secret));
                    }
                    None => pending_unlock = Some(secret),
                },
                AgentCmd::SecureAttention => desktop::send_sas(),
                AgentCmd::Shutdown => stop = true,
                cmd @ (AgentCmd::OfferDevices { .. } | AgentCmd::Mic { .. } | AgentCmd::Camera { .. }) => {
                    super::devices::handle(&mut Some(cmd), &emit);
                }
            }
        }
        clip_mode.store(if clipboard_mode.to_local() { 0 } else { 2 }, std::sync::atomic::Ordering::Relaxed);
        if stop {
            break;
        }
        let Some(p) = params.clone() else { continue };
        let fps = (p.max_fps as u32).clamp(10, 120);
        pacer.set_fps(fps);

        // ---- capture setup ----
        if cap.is_none() {
            desktop::attach_input_desktop();
            match Capturer::new(display_id) {
                Ok(c) => {
                    let scale = super::capture::outputs()
                        .ok()
                        .and_then(|l| l.into_iter().nth(display_id as usize))
                        .map(|o| display::scale_percent(o.desc.Monitor))
                        .unwrap_or(100);
                    info!("capturing {} at {}x{} ({scale}%){}", c.device_name, c.width, c.height, if virtual_on { ", virtual" } else { "" });
                    if let (true, Some((fw, fh))) = (virtual_on, fitted) {
                        if (c.width, c.height) != (fw, fh) {
                            // Windows put another mode back on its own (seen as the
                            // lock screen comes up): fit the Mac's size again.
                            if refit_for != fitted {
                                refit_for = fitted;
                                refits.clear();
                            }
                            refits.retain(|t| t.elapsed() < Duration::from_secs(10));
                            if refits.len() < 3 {
                                refits.push(Instant::now());
                                info!("virtual display went to {}x{} on its own; back to {fw}x{fh}", c.width, c.height);
                                drop(c);
                                if fit_to(fw, fh, 0, refresh_for(p.max_fps), desired_scale) == Fit::Virtual {
                                    continue;
                                }
                                virtual_on = false;
                                fitted = None;
                                continue;
                            }
                        }
                    }
                    match build_pipeline(&c, &p.codecs, fps, pacer.target_kbps, allow_full_range, allow_ten_bit && !no_ten_bit, software_only) {
                        Ok(pl) => {
                            // Software encoding (no GPU) at 3K/4K Retina is CPU-bound:
                            // step down to 1× logical pixels at 100 % scale so motion stays smooth.
                            if matches!(pl, Pipeline::Sw { .. }) {
                                sw_no_hw = true;
                            }
                            if matches!(pl, Pipeline::Sw { .. })
                                && virtual_on
                                && desired_scale > 100
                                && c.width as u64 * c.height as u64 > 1920 * 1200
                            {
                                let factor = (desired_scale as f64 / 100.0).max(1.0);
                                let lw = ((c.width as f64 / factor).round() as u32 + 1) & !1;
                                let lh = ((c.height as f64 / factor).round() as u32 + 1) & !1;
                                info!("software encoder only: stepping virtual display from {}x{} ({desired_scale}%) to {lw}x{lh} (100%)", c.width, c.height);
                                desired_scale = 100;
                                drop(pl);
                                drop(c);
                                if fit_to(lw, lh, 0, refresh_for(p.max_fps), 100) == Fit::Virtual {
                                    fitted = Some(fit_size(lw, lh));
                                    continue;
                                }
                                virtual_on = false;
                                fitted = None;
                                continue;
                            }
                            info!("encoder: {}", pl.describe());
                            pipe = Some(pl);
                        }
                        Err(e) => {
                            warn!("no encoder: {e:#}");
                            emit(AgentEvent::Exited(format!("encoder: {e}")));
                            return Ok(());
                        }
                    }
                    match &input {
                        Some(tx) => {
                            let _ = tx.send(InputCmd::Rect(c.rect));
                        }
                        None => {
                            input = Some(spawn_input(c.rect));
                            *INPUT.lock().unwrap() = input.clone();
                        }
                    }
                    if let (Some(secret), Some(tx)) = (pending_unlock.take(), &input) {
                        let _ = tx.send(InputCmd::Unlock(secret));
                    }
                    let mut cur_info = host_info();
                    cur_info.active_display = display_id;
                    emit(AgentEvent::HostInfo(cur_info));
                    sync_extras(&mut extra_streams, virtual_on, &p.codecs, fps, pacer.target_kbps, &emit);
                    cap = Some(c);
                    want_key = true;
                    dirty = true;
                    lost_since = None;
                }
                Err(e) => {
                    if lost_since.is_none() {
                        warn!("capture unavailable: {e:#}");
                        lost_since = Some(Instant::now());
                    }
                    // No screen at all (lid closed, no monitor): the virtual one
                    // is the only way to show anything.
                    if !virtual_on && !headless_tried && lost_since.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
                        headless_tried = true;
                        if super::capture::outputs().is_ok_and(|l| l.is_empty()) {
                            let (w, h) = p.resolution.unwrap_or((1920, 1080));
                            info!("no screen is on; using the virtual display");
                            let hz = refresh_for(p.max_fps);
                            if fit_to(w, h, 0, hz, desired_scale) == Fit::Virtual {
                                virtual_on = true;
                                fitted = Some(fit_size(w, h));
                                fitted_hz = hz;
                                display_id = 0;
                                watch_display.store(display_id, Ordering::Relaxed);
                                continue;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }
        if pipe.is_none() {
            let c = cap.as_ref().unwrap();
            match build_pipeline(c, &p.codecs, fps, pacer.target_kbps, allow_full_range, allow_ten_bit && !no_ten_bit, software_only) {
                Ok(pl) => {
                    info!("encoder: {}", pl.describe());
                    pipe = Some(pl);
                    want_key = true;
                }
                Err(e) => {
                    warn!("no encoder: {e:#}");
                    emit(AgentEvent::Exited(format!("encoder: {e}")));
                    return Ok(());
                }
            }
        }

        // ---- grab ----
        let now = Instant::now();
        let refine_due = !dirty && refine_after(refines).is_some_and(|d| now.duration_since(last_change) > d);
        let pending = dirty || want_key || refine_due;
        let timeout = if pending || !pacer.may_send() { 0 } else { 12 };
        let c = cap.as_mut().unwrap();
        match c.grab(timeout) {
            Ok(Grab::Frame) => {
                dirty = true;
                last_change = Instant::now();
                refines = 0;
            }
            Ok(Grab::Idle) => {}
            Ok(Grab::Lost) | Err(_) => {
                cap = None;
                pipe = None;
                continue;
            }
        }
        // ---- cursor ----
        // On another of the PC's screens, that screen's stream sends the pointer.
        if !extra_streams.is_empty() && !c.pointer.visible && !pointer_within(c.rect) {
            last_cursor = None;
        } else if c.pointer.shape_changed || last_cursor.map(|l| l.1) != Some(c.pointer.visible) {
            c.pointer.shape_changed = false;
            if let Some(shape) = &c.pointer.shape {
                let id = cursor::shape_id(shape);
                let first = sent_shapes.insert(id);
                if last_cursor != Some((id, c.pointer.visible)) {
                    emit(AgentEvent::Cursor { id, visible: c.pointer.visible, shape: first.then(|| shape.clone()) });
                    last_cursor = Some((id, c.pointer.visible));
                }
            }
        }

        // ---- encode ----
        let now = Instant::now();
        let refine_due = !dirty && refine_after(refines).is_some_and(|d| now.duration_since(last_change) > d);
        if !(dirty || want_key || refine_due) || !pacer.may_send() {
            continue;
        }
        let pace = pipe.as_ref().map_or(fps, |p| p.fps(fps));
        // 85% pacing floor tolerates ±1 ms DWM VSync jitter so a 60/120 Hz display
        // never drops a vsync, while still pacing higher-rate monitors cleanly.
        let min_gap = Duration::from_micros(850_000 / pace.max(1) as u64);
        let since_encode = now.duration_since(last_encode);
        if since_encode < min_gap && !want_key {
            pace_wait = Some((min_gap - since_encode).min(Duration::from_millis(4)));
            continue;
        }
        let refine = refine_due && !dirty;
        let pl = pipe.as_mut().unwrap();
        // Push still-screen refinement passes toward MinQP (4) so static text
        // snaps to near-lossless sharpness within 120 ms on both LAN and relay.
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
        let result = encode(pl, c, key);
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
                if pl.ten_bit() {
                    flags |= video_flags::TEN_BIT;
                }
                let header = VideoHeader {
                    frame_id,
                    flags,
                    codec: pl.codec(),
                    width: (c.width & !1) as u16,
                    height: (c.height & !1) as u16,
                    capture_us,
                    encode_us,
                };
                pacer.on_sent(frame_id, now_us(), data.len());
                frame_id = frame_id.wrapping_add(1);
                s_frames += 1;
                s_bytes += data.len();
                s_enc += encode_us as u64;
                emit(AgentEvent::video(&header, data));
            }
            Ok(None) => {}
            Err(e) => {
                warn!("encode failed: {e:#}");
                if matches!(pipe, Some(Pipeline::Hw { .. })) {
                    hw_failures.retain(|t| t.elapsed() < Duration::from_secs(60));
                    hw_failures.push(Instant::now());
                    if hw_failures.len() >= 3 && !software_only {
                        hw_failures.clear();
                        if pipe.as_ref().is_some_and(Pipeline::ten_bit) && !no_ten_bit {
                            warn!("10-bit hardware encoder keeps failing; stepping down to 8-bit hardware");
                            no_ten_bit = true;
                        } else {
                            warn!("hardware encoder keeps failing; switching to software");
                            software_only = true;
                        }
                    }
                }
                cap = None;
                pipe = None;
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
                width: c.width,
                height: c.height,
            }));
            stats_at = Instant::now();
            (s_frames, s_bytes, s_enc) = (0, 0, 0);
        }
    }
    watch_stop.store(true, Ordering::Relaxed);
    *INPUT.lock().unwrap() = None;
    if let Some(tx) = input {
        let _ = tx.send(InputCmd::Stop);
    }
    Ok(())
}

/// Watches lock/unlock and display hotplug on a background thread so
/// `CreateDXGIFactory1` and `EnumDisplaySettingsW` never stall the capture loop.
fn spawn_display_watch(stop: Arc<AtomicBool>, display_id: Arc<AtomicU32>, emit: Emit) {
    let _ = std::thread::Builder::new().name("display-watch".into()).spawn(move || {
        let mut info = host_info();
        while !stop.load(Ordering::Relaxed) {
            for _ in 0..5 {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let state = desktop::state();
            let displays = super::capture::display_infos();
            if state != info.desktop || displays.len() != info.displays.len() {
                info.desktop = state;
                info.displays = displays;
                info.active_display = display_id.load(Ordering::Relaxed);
                info.user = desktop::session_user(desktop::current_session());
                emit(AgentEvent::HostInfo(info.clone()));
            }
        }
    });
}

// ---------------------------------------------------------------- extra displays

/// What the session asked for: more virtual monitors beside the main one.
static EXTRAS: std::sync::Mutex<Vec<super::vdisplay::Extra>> = std::sync::Mutex::new(Vec::new());
/// GDI names of the extra virtual monitors the last fit turned on.
static EXTRA_NAMES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

enum ExtraCmd {
    Key,
    Ack(u32),
    Bitrate(u32),
}

/// One extra Mac screen: its own capture and encoder on its own thread.
struct ExtraStream {
    display: u8,
    name: String,
    tx: Sender<ExtraCmd>,
    stop: Arc<AtomicBool>,
    rect: Arc<std::sync::Mutex<Option<windows::Win32::Foundation::RECT>>>,
}

impl Drop for ExtraStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn output_index(name: &str) -> Option<u32> {
    super::capture::outputs()
        .ok()?
        .iter()
        .position(|o| String::from_utf16_lossy(&o.desc.DeviceName).trim_end_matches('\0') == name)
        .map(|i| i as u32)
}

fn spawn_extra(display: u8, name: String, codecs: Vec<Codec>, fps: u32, kbps: u32, emit: Emit) -> ExtraStream {
    let (tx, rx) = channel::<ExtraCmd>();
    let stop = Arc::new(AtomicBool::new(false));
    let rect = Arc::new(std::sync::Mutex::new(None));
    let (stop2, rect2, name2) = (stop.clone(), rect.clone(), name.clone());
    std::thread::Builder::new()
        .name(format!("display {display}"))
        .spawn(move || run_extra(display, &name2, &codecs, fps, kbps, rx, &stop2, &rect2, &emit))
        .ok();
    ExtraStream { display, name, tx, stop, rect }
}

#[allow(clippy::too_many_arguments)]
fn run_extra(
    display: u8,
    name: &str,
    codecs: &[Codec],
    fps: u32,
    mut kbps: u32,
    rx: Receiver<ExtraCmd>,
    stop: &AtomicBool,
    rect: &std::sync::Mutex<Option<windows::Win32::Foundation::RECT>>,
    emit: &Emit,
) {
    let screen = display;
    let fps = fps.clamp(10, 60);
    let min_gap = Duration::from_micros(850_000 / fps as u64);
    let mut cap: Option<Capturer> = None;
    let mut pipe: Option<Pipeline> = None;
    let (mut frame_id, mut acked) = (0u32, 0u32);
    let (mut want_key, mut dirty, mut refines) = (true, false, 0u32);
    let mut last_change = Instant::now();
    let mut last_encode = Instant::now() - Duration::from_secs(1);
    let mut sent_shapes: HashSet<u64> = HashSet::new();
    let mut failures = 0u32;
    info!("display {}: streaming {name}", screen);
    while !stop.load(Ordering::Relaxed) {
        while let Ok(c) = rx.try_recv() {
            match c {
                ExtraCmd::Key => want_key = true,
                ExtraCmd::Ack(id) => acked = id,
                ExtraCmd::Bitrate(k) => {
                    kbps = k;
                    if let Some(p) = &mut pipe {
                        p.set_bitrate(k);
                    }
                }
            }
        }
        if cap.is_none() {
            desktop::attach_input_desktop();
            let made = output_index(name)
                .ok_or_else(|| anyhow::anyhow!("{name} is not on"))
                .and_then(Capturer::new)
                .and_then(|c| build_pipeline(&c, codecs, fps, kbps, false, false, false).map(|p| (c, p)));
            match made {
                Ok((c, p)) if c.device_name == name => {
                    info!("display {}: capturing {name} at {}x{}, {}", screen, c.width, c.height, p.describe());
                    *rect.lock().unwrap() = Some(c.rect);
                    cap = Some(c);
                    pipe = Some(p);
                    want_key = true;
                    failures = 0;
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(250)),
                Err(e) => {
                    failures += 1;
                    if failures == 1 || failures % 40 == 0 {
                        warn!("display {}: {e:#}", screen);
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            continue;
        }
        let c = cap.as_mut().unwrap();
        let in_flight = frame_id.wrapping_sub(acked.wrapping_add(1));
        let refine_due = !dirty && refine_after(refines).is_some_and(|d| last_change.elapsed() > d);
        let pending = dirty || want_key || refine_due;
        match c.grab(if pending { 0 } else { 16 }) {
            Ok(Grab::Frame) => {
                dirty = true;
                last_change = Instant::now();
                refines = 0;
            }
            Ok(Grab::Idle) => {}
            Ok(Grab::Lost) | Err(_) => {
                cap = None;
                pipe = None;
                continue;
            }
        }
        if c.pointer.shape_changed {
            c.pointer.shape_changed = false;
            if let (true, Some(shape)) = (c.pointer.visible, &c.pointer.shape) {
                let id = cursor::shape_id(shape);
                let first = sent_shapes.insert(id);
                emit(AgentEvent::Cursor { id, visible: true, shape: first.then(|| shape.clone()) });
            }
        }
        let refine_due = !dirty && refine_after(refines).is_some_and(|d| last_change.elapsed() > d);
        if !(dirty || want_key || refine_due) {
            continue;
        }
        // Up to 4 frames unacknowledged, so a slow link never queues seconds of video.
        if (in_flight as i32) >= 4 && !want_key {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let since = last_encode.elapsed();
        if since < min_gap && !want_key {
            std::thread::sleep((min_gap - since).min(Duration::from_millis(4)));
            continue;
        }
        let refine = refine_due && !dirty;
        let pl = pipe.as_mut().unwrap();
        if refine {
            refines += 1;
            pl.set_bitrate(kbps.saturating_mul(3));
        }
        let capture_us = now_us();
        let t0 = Instant::now();
        let result = encode(pl, c, want_key);
        if refine {
            pl.set_bitrate(kbps);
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
                if pl.full_range() {
                    flags |= video_flags::FULL_RANGE;
                }
                if pl.ten_bit() {
                    flags |= video_flags::TEN_BIT;
                }
                let header = VideoHeader {
                    frame_id,
                    flags,
                    codec: pl.codec(),
                    width: (c.width & !1) as u16,
                    height: (c.height & !1) as u16,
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
            Ok(None) => {}
            Err(e) => {
                warn!("display {}: encode failed: {e:#}", screen);
                cap = None;
                pipe = None;
            }
        }
    }
    info!("display {}: stopped", screen);
}

fn pointer_within(r: windows::Win32::Foundation::RECT) -> bool {
    let mut p = windows::Win32::Foundation::POINT::default();
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) }.is_err() {
        return true;
    }
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

/// Starts, keeps or stops the extra streams to match the monitors that are on.
fn sync_extras(streams: &mut Vec<ExtraStream>, on: bool, codecs: &[Codec], fps: u32, kbps: u32, emit: &Emit) {
    let names: Vec<String> = if on { EXTRA_NAMES.lock().unwrap().clone() } else { Vec::new() };
    let same = streams.len() == names.len() && streams.iter().zip(&names).all(|(s, n)| &s.name == n);
    if same {
        return;
    }
    streams.clear();
    for (i, n) in names.into_iter().enumerate() {
        streams.push(spawn_extra(i as u8 + 1, n, codecs.to_vec(), fps, kbps, emit.clone()));
    }
}
