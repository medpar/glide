//! C ABI used by the macOS app (see include/glide.h).
//!
//! Callbacks run on Glide's own threads. After `glide_free` returns no
//! callback is running or will run again.

use crate::client::{self, Cmd, ConnectConfig, Event};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, STANDARD_NO_PAD as B64_STD_NP, URL_SAFE as B64_URL, URL_SAFE_NO_PAD as B64_URL_NP};
use glide_core::crypto::{Identity, b64};
use glide_core::*;
use serde_json::json;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

#[repr(C)]
pub struct GlideVideoInfo {
    pub frame_id: u32,
    pub flags: u32,
    pub codec: u32,
    pub width: u32,
    pub height: u32,
    pub capture_us: u64,
    pub encode_us: u32,
    /// Capture-to-arrival estimate, or -1 while unknown.
    pub latency_us: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GlideCallbacks {
    pub ctx: *mut c_void,
    pub on_event: Option<unsafe extern "C" fn(ctx: *mut c_void, kind: u32, json: *const c_char)>,
    pub on_video: Option<unsafe extern "C" fn(ctx: *mut c_void, info: *const GlideVideoInfo, data: *const u8, len: usize)>,
    pub on_cursor: Option<
        unsafe extern "C" fn(ctx: *mut c_void, id: u64, visible: bool, rgba: *const u8, w: u32, h: u32, hot_x: u32, hot_y: u32),
    >,
    /// A frame of extra display `display` (1, 2…) for "Use all monitors".
    pub on_display_video:
        Option<unsafe extern "C" fn(ctx: *mut c_void, display: u32, info: *const GlideVideoInfo, data: *const u8, len: usize)>,
}

unsafe impl Send for GlideCallbacks {}
unsafe impl Sync for GlideCallbacks {}

pub const EV_STATUS: u32 = 1;
pub const EV_CONNECTED: u32 = 2;
pub const EV_HOST_INFO: u32 = 3;
pub const EV_CLIPBOARD: u32 = 4;
pub const EV_STATS: u32 = 5;
pub const EV_PATH: u32 = 6;
pub const EV_DISCONNECTED: u32 = 7;
pub const EV_DEVICES: u32 = 8;
pub const EV_CAMERA_KEYFRAME: u32 = 9;
pub const EV_WAKE_INFO: u32 = 10;

pub struct GlideSession {
    handle: client::Handle,
    cbs: Arc<RwLock<Option<GlideCallbacks>>>,
    audio: Arc<AudioOut>,
    mic: Mutex<MicIn>,
    camera_frame: std::sync::atomic::AtomicU32,
}

/// The Mac's microphone on its way to the PC: 10 ms Opus packets.
#[derive(Default)]
struct MicIn {
    encoder: Option<glide_core::audio::Encoder>,
    pending: Vec<f32>,
    frame: Vec<f32>,
    seq: u32,
}

fn device_json(d: &DeviceState) -> serde_json::Value {
    match d {
        DeviceState::Unavailable(reason) => json!({ "state": "unavailable", "reason": reason }),
        DeviceState::Ready => json!({ "state": "ready" }),
        DeviceState::InUse => json!({ "state": "in_use" }),
    }
}

/// Decoded PC audio waiting for the Mac's output device.
struct AudioOut {
    decoder: Mutex<Option<glide_core::audio::Decoder>>,
    buffer: Mutex<glide_core::audio::JitterBuffer>,
    packets: std::sync::atomic::AtomicU64,
    flush_armed: std::sync::atomic::AtomicBool,
}

impl AudioOut {
    fn receive(self: &Arc<Self>, seq: u32, data: &[u8]) {
        let mut pcm = Vec::with_capacity(glide_core::audio::FRAME * glide_core::audio::CHANNELS * 2);
        let pending;
        {
            let mut d = self.decoder.lock().unwrap();
            if d.is_none() {
                *d = glide_core::audio::Decoder::new();
            }
            let ok = d.as_mut().is_some_and(|d| d.decode(seq, data, &mut pcm));
            pending = d.as_ref().is_some_and(|d| d.has_pending());
            if !ok {
                return;
            }
        }
        self.packets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !pcm.is_empty() {
            self.buffer.lock().unwrap().push(&pcm);
        }
        if pending && !self.flush_armed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let me = Arc::clone(self);
            runtime().spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                me.flush_armed.store(false, std::sync::atomic::Ordering::Release);
                let mut pcm = Vec::with_capacity(glide_core::audio::FRAME * glide_core::audio::CHANNELS * 2);
                {
                    let mut d = me.decoder.lock().unwrap();
                    if let Some(d) = d.as_mut() {
                        d.flush_overdue(&mut pcm);
                    }
                }
                if !pcm.is_empty() {
                    me.buffer.lock().unwrap().push(&pcm);
                }
            });
        }
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .thread_name("glide")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

fn emit(cbs: &RwLock<Option<GlideCallbacks>>, kind: u32, value: serde_json::Value) {
    let guard = cbs.read().unwrap();
    if let Some(cb) = guard.as_ref() {
        if let Some(f) = cb.on_event {
            let s = CString::new(value.to_string()).unwrap_or_default();
            unsafe { f(cb.ctx, kind, s.as_ptr()) };
        }
    }
}

#[repr(C)]
pub struct GlideClipItem {
    pub kind: u32,
    pub data: *const u8,
    pub len: usize,
}

pub const CLIP_TEXT: u32 = 0;
pub const CLIP_HTML: u32 = 1;
pub const CLIP_RTF: u32 = 2;
pub const CLIP_PNG: u32 = 3;

fn decode_clip_b64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    B64_STD
        .decode(s)
        .or_else(|_| B64_STD_NP.decode(s))
        .or_else(|_| B64_URL.decode(s))
        .or_else(|_| B64_URL_NP.decode(s))
        .ok()
}

fn clip_json(items: &[ClipItem]) -> serde_json::Value {
    // Standard base64 with padding matches Foundation's Data(base64Encoded:).
    json!({ "items": items.iter().map(|i| json!({
        "kind": format!("{:?}", i.kind).to_lowercase(),
        "data": B64_STD.encode(&i.data),
    })).collect::<Vec<_>>() })
}

/// Run as `ssh`'s ProxyCommand: carry the SSH connection on stdin and stdout
/// to the PC in `config_json` (as for `glide_connect`). Blocks until the
/// connection ends; messages go to stderr. Returns the process exit status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_ssh_proxy(config_json: *const c_char) -> i32 {
    let cfg: ConnectConfig = match serde_json::from_str(&unsafe { cstr(config_json) }) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("glide: {e}");
            return 2;
        }
    };
    let r = runtime().block_on(async {
        let (input, output) = crate::tunnel::stdio()?;
        crate::tunnel::run(cfg, "ssh", input, output, |_| {}).await
    });
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("glide: {e:#}");
            1
        }
    }
}

/// Start connecting. `config_json` follows `ConnectConfig`. Never returns null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_connect(config_json: *const c_char, callbacks: GlideCallbacks) -> *mut GlideSession {
    let cbs = Arc::new(RwLock::new(Some(callbacks)));
    let cfg: Result<ConnectConfig, _> = serde_json::from_str(&unsafe { cstr(config_json) });
    let c2 = cbs.clone();
    let audio = Arc::new(AudioOut {
        decoder: Mutex::new(None),
        buffer: Mutex::new(glide_core::audio::JitterBuffer::new()),
        packets: Default::default(),
        flush_armed: Default::default(),
    });
    let a2 = audio.clone();
    let events: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(move |e: Event| {
        let cbs = &c2;
        match e {
            Event::Status { stage, wrong } => emit(cbs, EV_STATUS, json!({ "stage": stage, "wrong": wrong })),
            Event::Connected { host, host_key, paired_now } => {
                emit(cbs, EV_CONNECTED, json!({ "host": host, "host_key": host_key, "paired_now": paired_now }))
            }
            Event::HostInfo(h) => emit(cbs, EV_HOST_INFO, json!(h)),
            Event::Clipboard(items) => emit(cbs, EV_CLIPBOARD, clip_json(&items)),
            Event::Stats(s) => emit(cbs, EV_STATS, json!(s)),
            Event::Path(p) => emit(cbs, EV_PATH, json!({ "path": format!("{p:?}").to_lowercase() })),
            Event::Disconnected { code, message } => emit(cbs, EV_DISCONNECTED, json!({ "code": code, "message": message })),
            Event::Video { header, data, latency_us } => {
                let guard = cbs.read().unwrap();
                if let Some(cb) = guard.as_ref() {
                    if let Some(f) = cb.on_video {
                        let info = GlideVideoInfo {
                            frame_id: header.frame_id,
                            flags: header.flags as u32,
                            codec: header.codec.as_u8() as u32,
                            width: header.width as u32,
                            height: header.height as u32,
                            capture_us: header.capture_us,
                            encode_us: header.encode_us,
                            latency_us,
                        };
                        unsafe { f(cb.ctx, &info, data.as_ptr(), data.len()) };
                    }
                }
            }
            Event::DisplayVideo { display, header, data } => {
                let guard = cbs.read().unwrap();
                if let Some(cb) = guard.as_ref() {
                    if let Some(f) = cb.on_display_video {
                        let info = GlideVideoInfo {
                            frame_id: header.frame_id,
                            flags: header.flags as u32,
                            codec: header.codec.as_u8() as u32,
                            width: header.width as u32,
                            height: header.height as u32,
                            capture_us: header.capture_us,
                            encode_us: header.encode_us,
                            latency_us: -1,
                        };
                        unsafe { f(cb.ctx, display as u32, &info, data.as_ptr(), data.len()) };
                    }
                }
            }
            Event::Cursor { id, visible, shape } => {
                let guard = cbs.read().unwrap();
                if let Some(cb) = guard.as_ref() {
                    if let Some(f) = cb.on_cursor {
                        match shape {
                            Some(s) => unsafe {
                                f(cb.ctx, id, visible, s.rgba.as_ptr(), s.width as u32, s.height as u32, s.hot_x as u32, s.hot_y as u32)
                            },
                            None => unsafe { f(cb.ctx, id, visible, std::ptr::null(), 0, 0, 0, 0) },
                        }
                    }
                }
            }
            Event::Audio { seq, data } => a2.receive(seq, &data),
            Event::Devices { mic, camera, camera_format } => emit(
                cbs,
                EV_DEVICES,
                json!({ "mic": device_json(&mic), "camera": device_json(&camera), "camera_format": camera_format.map(|f| json!({
                    "width": f.width, "height": f.height, "fps": f.fps,
                })) }),
            ),
            Event::CameraKeyframe => emit(cbs, EV_CAMERA_KEYFRAME, json!({})),
            Event::WakeInfo(adapters) => emit(
                cbs,
                EV_WAKE_INFO,
                json!({ "adapters": adapters.iter().map(|a| json!({
                    "mac": a.mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"),
                    "ipv4": a.ipv4.map(|(ip, prefix)| format!("{}.{}.{}.{}/{prefix}", ip[0], ip[1], ip[2], ip[3])),
                    "wired": a.wired,
                    "armed": a.armed,
                })).collect::<Vec<_>>() }),
            ),
        }
    });
    let handle = match cfg {
        Ok(cfg) => client::spawn(runtime().handle(), cfg, events),
        Err(e) => {
            let msg = format!("Invalid configuration: {e}");
            let cbs2 = cbs.clone();
            runtime().spawn(async move {
                emit(&cbs2, EV_DISCONNECTED, json!({ "code": "invalid", "message": msg }));
            });
            client::spawn_dead()
        }
    };
    Box::into_raw(Box::new(GlideSession { handle, cbs, audio, mic: Mutex::new(MicIn::default()), camera_frame: Default::default() }))
}

unsafe fn session<'a>(s: *mut GlideSession) -> Option<&'a GlideSession> {
    unsafe { s.as_ref() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_password(s: *mut GlideSession, password: *const c_char) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Password(unsafe { cstr(password) }));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_mouse_move(s: *mut GlideSession, x: u16, y: u16, seq: u16) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::InputLossy(InputEvent::MouseMove { x, y, seq }));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_mouse_button(s: *mut GlideSession, button: u8, down: bool, x: u16, y: u16) {
    let button = match button {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        _ => MouseButton::Forward,
    };
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Input(InputEvent::MouseButton { button, down, x, y }));
    }
}

/// Pointer motion on extra display `display` (1, 2…); 0 is the main one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_mouse_move_on(s: *mut GlideSession, display: u32, x: u16, y: u16, seq: u16) {
    if display == 0 {
        return unsafe { glide_mouse_move(s, x, y, seq) };
    }
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::InputOn { display: display as u8, event: InputEvent::MouseMove { x, y, seq }, lossy: true });
    }
}

/// A click on extra display `display` (1, 2…); 0 is the main one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_mouse_button_on(s: *mut GlideSession, display: u32, button: u8, down: bool, x: u16, y: u16) {
    if display == 0 {
        return unsafe { glide_mouse_button(s, button, down, x, y) };
    }
    let button = match button {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        _ => MouseButton::Forward,
    };
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::InputOn { display: display as u8, event: InputEvent::MouseButton { button, down, x, y }, lossy: false });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_wheel(s: *mut GlideSession, dx: i16, dy: i16) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Input(InputEvent::Wheel { dx, dy }));
    }
}

/// Set-1 scancode; add 0x100 for E0-prefixed keys.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_key(s: *mut GlideSession, scancode: u16, down: bool) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Input(InputEvent::Key { scancode, down }));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_text(s: *mut GlideSession, text: *const c_char) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Input(InputEvent::Text { text: unsafe { cstr(text) } }));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_release_all(s: *mut GlideSession) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Input(InputEvent::ReleaseAll));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_lock_keys(s: *mut GlideSession, caps: bool, num: bool) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Input(InputEvent::LockKeys { caps, num }));
    }
}

/// Control commands as JSON, e.g. {"select_display":1}, {"keyframe":true},
/// {"clipboard":[{"kind":"text","data":"<b64>"}]}, {"unlock":"…"}, {"sas":true},
/// {"set_resolution":[id,w,h]}, {"restore_resolution":id}, {"sound":"OnThisMac"},
/// {"clipboard_mode":"Bidirectional"}, {"max_bitrate":20000}.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_command(s: *mut GlideSession, command_json: *const c_char) {
    let Some(s) = (unsafe { session(s) }) else { return };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&unsafe { cstr(command_json) }) else { return };
    let send = |m: Msg| s.handle.send(Cmd::Msg(m));
    if let Some(id) = v.get("select_display").and_then(|x| x.as_u64()) {
        send(Msg::SelectDisplay { id: id as u32 });
    }
    if v.get("keyframe").is_some() {
        send(Msg::RequestKeyframe);
    }
    if let Some(d) = v.get("display_keyframe").and_then(|x| x.as_u64()) {
        send(Msg::DisplayKeyframe { display: d as u8 });
    }
    if let Some(items) = v.get("clipboard").and_then(|x| x.as_array()) {
        let items: Vec<ClipItem> = items
            .iter()
            .filter_map(|i| {
                let kind = match i.get("kind")?.as_str()? {
                    "text" => ClipKind::Text,
                    "html" => ClipKind::Html,
                    "rtf" => ClipKind::Rtf,
                    "png" => ClipKind::Png,
                    _ => return None,
                };
                let data = decode_clip_b64(i.get("data")?.as_str()?)?;
                Some(ClipItem { kind, data })
            })
            .collect();
        if !items.is_empty() {
            send(Msg::Clipboard { items });
        }
    }
    if let Some(secret) = v.get("unlock").and_then(|x| x.as_str()) {
        send(Msg::Unlock { secret: secret.to_string() });
    }
    if v.get("sas").is_some() {
        send(Msg::SecureAttention);
    }
    if let Some(a) = v.get("set_resolution").and_then(|x| x.as_array()) {
        if let [id, w, h] = a.as_slice() {
            send(Msg::SetResolution {
                id: id.as_u64().unwrap_or(0) as u32,
                width: w.as_u64().unwrap_or(0) as u32,
                height: h.as_u64().unwrap_or(0) as u32,
            });
        }
    }
    if let Some(id) = v.get("restore_resolution").and_then(|x| x.as_u64()) {
        send(Msg::RestoreResolution { id: id as u32 });
    }
    if let Some(sound) = v.get("sound").and_then(|x| serde_json::from_value::<SoundMode>(x.clone()).ok()) {
        send(Msg::SetAudio { sound });
    }
    if let Some(mode) = v.get("clipboard_mode").and_then(|x| serde_json::from_value::<ClipboardMode>(x.clone()).ok()) {
        send(Msg::SetClipboardMode { mode });
    }
    if let Some(kbps) = v.get("max_bitrate").and_then(|x| x.as_u64()) {
        send(Msg::SetMaxBitrate { kbps: kbps as u32 });
    }
    if let Some(list) = v.get("extra_displays").and_then(|x| x.as_array()) {
        let n = |d: &serde_json::Value, k: &str| d.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        let displays = list
            .iter()
            .map(|d| DisplaySpec {
                width: n(d, "width") as u32,
                height: n(d, "height") as u32,
                scale_percent: n(d, "scale_percent") as u32,
                x: n(d, "x") as i32,
                y: n(d, "y") as i32,
                hz: n(d, "hz") as u32,
            })
            .collect();
        send(Msg::ConfigureExtraDisplays { displays });
    }
    if let Some(o) = v.get("offer_devices").and_then(|x| x.as_object()) {
        let flag = |k: &str| o.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
        send(Msg::OfferDevices { mic: flag("mic"), camera: flag("camera") });
    }
    if let Some(cfg) = v.get("configure_stream").and_then(|x| x.as_object()) {
        let resolution = cfg.get("resolution").and_then(|x| x.as_array()).and_then(|a| {
            if let [w, h] = a.as_slice() {
                Some((w.as_u64()? as u32, h.as_u64()? as u32))
            } else {
                None
            }
        });
        let scale_percent = cfg.get("scale_percent").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        let max_fps = cfg.get("max_fps").and_then(|x| x.as_u64()).unwrap_or(0) as u8;
        let full_range = cfg.get("full_range").and_then(|x| x.as_bool()).unwrap_or(false);
        send(Msg::ConfigureStream { resolution, scale_percent, max_fps, full_range });
    }
}

/// Send clipboard items straight in binary (no JSON/base64 copies).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_send_clipboard(s: *mut GlideSession, items: *const GlideClipItem, count: usize) {
    let Some(s) = (unsafe { session(s) }) else { return };
    if items.is_null() || count == 0 {
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts(items, count) };
    let mut out = Vec::with_capacity(count);
    for item in slice {
        if item.data.is_null() || item.len == 0 {
            continue;
        }
        let kind = match item.kind {
            CLIP_TEXT => ClipKind::Text,
            CLIP_HTML => ClipKind::Html,
            CLIP_RTF => ClipKind::Rtf,
            CLIP_PNG => ClipKind::Png,
            _ => continue,
        };
        let data = unsafe { std::slice::from_raw_parts(item.data, item.len) }.to_vec();
        out.push(ClipItem { kind, data });
    }
    if !out.is_empty() {
        s.handle.send(Cmd::Msg(Msg::Clipboard { items: out }));
    }
}

/// Fill `frames` samples of each channel (48 kHz) with the PC's audio.
/// Real-time safe: never blocks; plays silence if audio isn't ready.
/// Returns how many frames held real audio.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_audio_pull(s: *const GlideSession, left: *mut f32, right: *mut f32, frames: u32) -> u32 {
    if left.is_null() || right.is_null() {
        return 0;
    }
    let l = unsafe { std::slice::from_raw_parts_mut(left, frames as usize) };
    let r = unsafe { std::slice::from_raw_parts_mut(right, frames as usize) };
    let Some(s) = (unsafe { s.as_ref() }) else {
        l.fill(0.0);
        r.fill(0.0);
        return 0;
    };
    match s.audio.buffer.try_lock() {
        Ok(mut b) => b.pull(l, r) as u32,
        Err(_) => {
            l.fill(0.0);
            r.fill(0.0);
            0
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct GlideAudioStats {
    pub packets: u64,
    pub played_frames: u64,
    pub underruns: u64,
    pub buffered_ms: f32,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_audio_stats(s: *const GlideSession) -> GlideAudioStats {
    let Some(s) = (unsafe { s.as_ref() }) else { return GlideAudioStats::default() };
    let b = s.audio.buffer.lock().unwrap();
    GlideAudioStats {
        packets: s.audio.packets.load(std::sync::atomic::Ordering::Relaxed),
        played_frames: b.played_frames,
        underruns: b.underruns,
        buffered_ms: b.buffered_ms(),
    }
}

/// The Mac's microphone: `frames` interleaved samples of `channels` (1 or 2)
/// at 48 kHz. Sent to the PC in 10 ms Opus packets. Call from one thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_mic_push(s: *const GlideSession, samples: *const f32, frames: u32, channels: u32) {
    use glide_core::audio::{CHANNELS, Encoder, FRAME};
    let Some(s) = (unsafe { s.as_ref() }) else { return };
    if samples.is_null() || frames == 0 || !(1..=2).contains(&channels) {
        return;
    }
    let input = unsafe { std::slice::from_raw_parts(samples, frames as usize * channels as usize) };
    let Ok(mut mic) = s.mic.lock() else { return };
    let MicIn { encoder, pending, frame, seq } = &mut *mic;
    if encoder.is_none() {
        *encoder = Encoder::new_voice(64_000);
    }
    if channels == 1 {
        pending.extend(input.iter().flat_map(|&v| [v, v]));
    } else {
        pending.extend_from_slice(input);
    }
    let packet = FRAME * CHANNELS;
    let mut start = 0;
    while pending.len() - start >= packet {
        frame.clear();
        frame.extend_from_slice(&pending[start..start + packet]);
        start += packet;
        let cur_seq = *seq;
        *seq = seq.wrapping_add(1);
        if let Some(data) = encoder.as_mut().and_then(|e| e.encode(frame)) {
            s.handle.send(Cmd::Mic { seq: cur_seq, data });
        }
    }
    pending.drain(..start);
}

/// The microphone stopped: the next push starts a new stream.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_mic_reset(s: *const GlideSession) {
    if let Some(s) = unsafe { s.as_ref() } {
        if let Ok(mut mic) = s.mic.lock() {
            mic.pending.clear();
        }
    }
}

/// The Mac's camera: one H.264 frame in Annex B form (start codes, with SPS
/// and PPS before each keyframe).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_camera_frame(s: *const GlideSession, data: *const u8, len: usize, keyframe: bool, width: u32, height: u32) {
    let Some(s) = (unsafe { s.as_ref() }) else { return };
    if data.is_null() || len == 0 {
        return;
    }
    let frame_id = s.camera_frame.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let header = VideoHeader {
        frame_id,
        flags: if keyframe { video_flags::KEYFRAME } else { 0 },
        codec: Codec::H264,
        width: width.min(u16::MAX as u32) as u16,
        height: height.min(u16::MAX as u32) as u16,
        capture_us: now_us(),
        encode_us: 0,
    };
    let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    s.handle.send(Cmd::Camera { header, data });
}

/// Ask the session to end; a disconnected event follows.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_disconnect(s: *mut GlideSession) {
    if let Some(s) = unsafe { session(s) } {
        s.handle.send(Cmd::Disconnect);
    }
}

/// Release the session. Must not be called from inside a callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_free(s: *mut GlideSession) {
    if s.is_null() {
        return;
    }
    let s = unsafe { Box::from_raw(s) };
    s.handle.send(Cmd::Disconnect);
    *s.cbs.write().unwrap() = None;
}

/// New device identity (base64); free with glide_string_free.
#[unsafe(no_mangle)]
pub extern "C" fn glide_generate_identity() -> *mut c_char {
    CString::new(b64(&Identity::generate().to_bytes())).unwrap().into_raw()
}

/// Short fingerprint of a base64 public key, for display.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_fingerprint(key_b64: *const c_char) -> *mut c_char {
    let k = glide_core::crypto::unb64(&unsafe { cstr(key_b64) }).unwrap_or_default();
    CString::new(glide_core::crypto::fingerprint(&k)).unwrap().into_raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn glide_version() -> *const c_char {
    static V: OnceLock<CString> = OnceLock::new();
    V.get_or_init(|| CString::new(VERSION).unwrap()).as_ptr()
}

/// Default relay URL compiled into this build.
#[unsafe(no_mangle)]
pub extern "C" fn glide_default_relay() -> *const c_char {
    static V: OnceLock<CString> = OnceLock::new();
    V.get_or_init(|| CString::new(DEFAULT_RELAY).unwrap()).as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_base64_accepts_standard_and_urlsafe() {
        // Binary bytes whose standard base64 contains '+', '/', and '=' padding
        // (including PNG signature and 0xFB/0xFF bytes).
        let raw: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0xFB, 0xFF, 0xFE, 0x3E, 0x3F];
        let std_b64 = B64_STD.encode(&raw);
        assert!(std_b64.contains('+') || std_b64.contains('/') || std_b64.contains('='));
        assert_eq!(decode_clip_b64(&std_b64).as_deref(), Some(raw.as_slice()));
        let url_b64 = b64(&raw);
        assert_eq!(decode_clip_b64(&url_b64).as_deref(), Some(raw.as_slice()));

        // clip_json must emit standard base64 with '=' padding for Foundation Data(base64Encoded:).
        let j = clip_json(&[ClipItem { kind: ClipKind::Png, data: raw.clone() }]);
        let encoded = j["items"][0]["data"].as_str().unwrap();
        assert_eq!(encoded, std_b64);
        assert_eq!(encoded.len() % 4, 0);
        assert!(!encoded.contains('-') && !encoded.contains('_'));
    }
}

// ---- the "files" tunnel ----

/// Called with one JSON event: {"event":"open"}, {"event":"progress","xfer","sent","total"},
/// {"event":"done","xfer","place"}, {"event":"fetched","xfer","paths"}, {"event":"failed","xfer","reason"},
/// {"event":"clipboard","token","entries":[{"path","dir","size"}]}, {"event":"shared","drive","error"},
/// {"event":"closed","reason"}.
pub type GlideFilesEvent = Option<unsafe extern "C" fn(ctx: *mut std::ffi::c_void, json: *const c_char)>;

struct FilesCb {
    ctx: *mut std::ffi::c_void,
    f: GlideFilesEvent,
}
unsafe impl Send for FilesCb {}
unsafe impl Sync for FilesCb {}

pub struct GlideFiles {
    handle: crate::files::Handle,
    cbs: Arc<RwLock<Option<FilesCb>>>,
    next: std::sync::atomic::AtomicU32,
}

fn files_json(e: crate::files::Event) -> serde_json::Value {
    use crate::files::Event as E;
    match e {
        E::Open => json!({ "event": "open" }),
        E::Progress { xfer, sent, total } => json!({ "event": "progress", "xfer": xfer, "sent": sent, "total": total }),
        E::Done { xfer, place } => json!({ "event": "done", "xfer": xfer, "place": place }),
        E::Fetched { xfer, paths } => json!({ "event": "fetched", "xfer": xfer, "paths": paths }),
        E::Failed { xfer, reason } => json!({ "event": "failed", "xfer": xfer, "reason": reason }),
        E::Clipboard { token, entries } => json!({
            "event": "clipboard",
            "token": token,
            "entries": entries.iter().map(|e| json!({ "path": e.path, "dir": e.dir, "size": e.size })).collect::<Vec<_>>(),
        }),
        E::Shared { drive, error } => json!({ "event": "shared", "drive": drive, "error": error }),
        E::Closed { reason } => json!({ "event": "closed", "reason": reason }),
    }
}

/// Opens the files tunnel to the PC in `config_json` (as for glide_connect).
/// Events come on Glide's threads. Free with glide_files_free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_files_open(config_json: *const c_char, ctx: *mut std::ffi::c_void, on_event: GlideFilesEvent) -> *mut GlideFiles {
    let cbs = Arc::new(RwLock::new(Some(FilesCb { ctx, f: on_event })));
    let c2 = cbs.clone();
    let events: Arc<dyn Fn(crate::files::Event) + Send + Sync> = Arc::new(move |e| {
        let guard = c2.read().unwrap();
        if let Some(FilesCb { ctx, f: Some(f) }) = guard.as_ref() {
            let s = CString::new(files_json(e).to_string()).unwrap_or_default();
            unsafe { f(*ctx, s.as_ptr()) };
        }
    });
    let cfg: ConnectConfig = match serde_json::from_str(&unsafe { cstr(config_json) }) {
        Ok(c) => c,
        Err(e) => {
            let ev = events.clone();
            runtime().spawn(async move { ev(crate::files::Event::Closed { reason: format!("bad config: {e}") }) });
            ConnectConfig { host_id: String::new(), ..Default::default() }
        }
    };
    let handle = crate::files::spawn(runtime().handle(), cfg, events);
    Box::into_raw(Box::new(GlideFiles { handle, cbs, next: std::sync::atomic::AtomicU32::new(1) }))
}

fn json_paths(s: &str) -> Vec<std::path::PathBuf> {
    serde_json::from_str::<Vec<String>>(s).unwrap_or_default().into_iter().map(Into::into).collect()
}

/// Sends files and folders (a JSON array of paths) to the PC: purpose 0
/// drops them where the PC's pointer is, 1 puts them on its clipboard.
/// Returns the transfer's number.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_files_send(f: *const GlideFiles, paths_json: *const c_char, purpose: u32) -> u32 {
    let Some(f) = (unsafe { f.as_ref() }) else { return 0 };
    let xfer = f.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let purpose = if purpose == 1 { glide_core::files::Purpose::Paste } else { glide_core::files::Purpose::Drop };
    f.handle.send(crate::files::Cmd::Send { xfer, paths: json_paths(&unsafe { cstr(paths_json) }), purpose });
    xfer
}

/// Copies the files of the PC's clipboard `token` into the folder `dest`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_files_fetch(f: *const GlideFiles, token: u64, dest: *const c_char) -> u32 {
    let Some(f) = (unsafe { f.as_ref() }) else { return 0 };
    let xfer = f.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    f.handle.send(crate::files::Cmd::Fetch { xfer, token, dest: unsafe { cstr(dest) }.into() });
    xfer
}

/// Shows Mac folders on the PC as a drive named `label`:
/// [{"name","path","read_only"}]; an empty array stops.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_files_share(f: *const GlideFiles, label: *const c_char, folders_json: *const c_char) {
    let Some(f) = (unsafe { f.as_ref() }) else { return };
    #[derive(serde::Deserialize)]
    struct Folder {
        name: String,
        path: String,
        #[serde(default)]
        read_only: bool,
    }
    let folders: Vec<Folder> = serde_json::from_str(&unsafe { cstr(folders_json) }).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let folders = folders
        .into_iter()
        .filter_map(|x| {
            let name = glide_core::files::windows_name(x.name.trim());
            let name = glide_core::files::unique_name(&name, |n| seen.contains(&n.to_lowercase()));
            seen.insert(name.to_lowercase());
            Some((name, std::path::PathBuf::from(x.path), x.read_only))
        })
        .collect();
    f.handle.send(crate::files::Cmd::Share { label: unsafe { cstr(label) }, folders });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_files_cancel(f: *const GlideFiles, xfer: u32) {
    if let Some(f) = unsafe { f.as_ref() } {
        f.handle.send(crate::files::Cmd::Cancel { xfer });
    }
}

/// Closes the tunnel. Must not be called from inside a callback; no callback runs after it returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn glide_files_free(f: *mut GlideFiles) {
    if f.is_null() {
        return;
    }
    let f = unsafe { Box::from_raw(f) };
    *f.cbs.write().unwrap() = None;
    drop(f.handle);
}
