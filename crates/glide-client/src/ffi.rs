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

pub struct GlideSession {
    handle: client::Handle,
    cbs: Arc<RwLock<Option<GlideCallbacks>>>,
    audio: Arc<AudioOut>,
}

/// Decoded PC audio waiting for the Mac's output device.
struct AudioOut {
    decoder: Mutex<Option<glide_core::audio::Decoder>>,
    buffer: Mutex<glide_core::audio::JitterBuffer>,
    packets: std::sync::atomic::AtomicU64,
}

impl AudioOut {
    fn receive(&self, seq: u32, data: &[u8]) {
        let mut pcm = Vec::with_capacity(glide_core::audio::FRAME * glide_core::audio::CHANNELS * 2);
        {
            let mut d = self.decoder.lock().unwrap();
            if d.is_none() {
                *d = glide_core::audio::Decoder::new();
            }
            let ok = d.as_mut().is_some_and(|d| d.decode(seq, data, &mut pcm));
            if !ok {
                return;
            }
        }
        self.packets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.buffer.lock().unwrap().push(&pcm);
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
    Box::into_raw(Box::new(GlideSession { handle, cbs, audio }))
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
