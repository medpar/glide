//! A session's native parts on Windows and the `gn_*` C ABI that the C# app
//! calls (include/glide_native.h).
//!
//! `gn_open` starts glide-client's session with callbacks that land here:
//! video goes to the decoder and on to the renderer, the cursor and the
//! clipboard are handled here, and every other event goes on to the app.
//! The app uses the returned session's `glide_*` functions for everything
//! else (password, wheel, commands…).

mod audio;
mod clipboard;
mod clipimage;
mod cursor;
mod decode;
mod gpu;
mod keyboard;
mod mf;
mod render;
mod system;
mod update;

use glide_client::ffi::*;
use serde_json::Value;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Events added to glide-client's (`GLIDE_EV_*`).
/// `{"width","height"}`: the picture is on screen, at this size (first
/// frame and every change).
const EV_PICTURE: u32 = 100;
/// `{"cursor":HCURSOR}`: the cursor to show over the picture (a blank one
/// while the PC hides its pointer). Valid until `gn_close`.
const EV_CURSOR: u32 = 101;

pub(crate) type EventFn = unsafe extern "C" fn(ctx: *mut c_void, kind: u32, json: *const c_char);

/// The app's event callback. It runs on Glide's threads.
#[derive(Clone, Copy)]
pub(crate) struct Sink {
    f: EventFn,
    ctx: usize,
}

impl Sink {
    pub(crate) fn emit(&self, kind: u32, json: &str) {
        let c = CString::new(json).unwrap_or_default();
        unsafe { (self.f)(self.ctx as *mut c_void, kind, c.as_ptr()) }
    }
}

/// glide-client's session, which may be used from any thread until
/// `glide_free`. Null until `glide_connect` has returned.
#[derive(Default)]
pub(crate) struct Glide(AtomicPtr<GlideSession>);

impl Glide {
    pub(crate) fn get(&self) -> *mut GlideSession {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn command(&self, json: &str) {
        let s = self.get();
        if !s.is_null() {
            let c = CString::new(json).unwrap_or_default();
            unsafe { glide_command(s, c.as_ptr()) };
        }
    }
}

/// What glide-client's callbacks reach (their `ctx`).
struct Shared {
    sink: Sink,
    video: decode::Input,
    /// The picture's scale on screen, for the cursor's size.
    picture: render::Frames,
    cursors: Mutex<cursor::Cursors>,
    clipboard: Option<clipboard::Remote>,
    /// The PC uses ⌘ shortcuts (a Mac): Ctrl and the Windows key swap.
    swap_ctrl: Arc<AtomicBool>,
}

/// A session, as the app holds it.
pub struct Conn {
    glide: Arc<Glide>,
    shared: *const Shared,
    render: render::Renderer,
    decoder: Option<decode::Decoder>,
    audio: Option<audio::Player>,
    clipboard: Option<clipboard::Sync>,
    swap_ctrl: Arc<AtomicBool>,
    seq: AtomicU16,
}

unsafe extern "C" fn on_event(ctx: *mut c_void, kind: u32, json: *const c_char) {
    let sh = unsafe { &*(ctx as *const Shared) };
    let text = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    match kind {
        EV_CONNECTED | EV_HOST_INFO => {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                let host = if kind == EV_CONNECTED { &v["host"] } else { &v };
                if let Some(os) = host["os"].as_str() {
                    let mac = !glide_core::Platform::of(os).uses_ctrl_shortcuts();
                    sh.swap_ctrl.store(mac, Ordering::Relaxed);
                }
            }
            if kind == EV_CONNECTED
                && let Some(c) = &sh.clipboard
            {
                c.connected();
            }
        }
        EV_CLIPBOARD => {
            if let Some(c) = &sh.clipboard {
                c.apply(&text);
            }
            return;
        }
        _ => {}
    }
    sh.sink.emit(kind, &text);
}

unsafe extern "C" fn on_video(ctx: *mut c_void, info: *const GlideVideoInfo, data: *const u8, len: usize) {
    let sh = unsafe { &*(ctx as *const Shared) };
    let (info, data) = unsafe { (&*info, std::slice::from_raw_parts(data, len)) };
    sh.video.submit(info, data);
}

unsafe extern "C" fn on_cursor(ctx: *mut c_void, id: u64, visible: bool, rgba: *const u8, w: u32, h: u32, hot_x: u32, hot_y: u32) {
    let sh = unsafe { &*(ctx as *const Shared) };
    let shape = (!rgba.is_null()).then(|| unsafe { std::slice::from_raw_parts(rgba, (w * h * 4) as usize) });
    let scale = sh.picture.scale();
    let shown = sh.cursors.lock().unwrap().update(id, visible, shape, w, h, hot_x, hot_y, scale);
    if let Some(handle) = shown {
        sh.sink.emit(EV_CURSOR, &format!("{{\"cursor\":{handle}}}"));
    }
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

fn out_string(s: String) -> *mut c_char {
    CString::new(s).map(CString::into_raw).unwrap_or(std::ptr::null_mut())
}

/// Starts a session. `config_json` is glide-client's `ConnectConfig`; its
/// "sound" and "clipboard" also decide what runs here. `on_event` gets
/// glide-client's events (`GLIDE_EV_*`, without the clipboard's) and this
/// library's (`EV_PICTURE`, `EV_CURSOR`), on Glide's threads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_open(config_json: *const c_char, on_event_fn: EventFn, ctx: *mut c_void) -> *mut Conn {
    let config = cstr(config_json);
    let cfg: Value = serde_json::from_str(&config).unwrap_or_default();
    let sink = Sink { f: on_event_fn, ctx: ctx as usize };
    let glide = Arc::new(Glide::default());
    let gpu = gpu::Gpu::new().map_err(|e| tracing::warn!("no Direct3D 11 device: {e:#}")).ok();
    let render = render::Renderer::new(gpu.clone(), sink);
    let decoder = decode::Decoder::start(gpu, render.frames(), glide.clone());
    let clip_mode = cfg["clipboard"].as_str().unwrap_or("Bidirectional").to_string();
    let clipboard = clipboard::Sync::start(&clip_mode, glide.clone());
    let swap_ctrl = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Shared {
        sink,
        video: decoder.input(),
        picture: render.frames(),
        cursors: Mutex::new(cursor::Cursors::default()),
        clipboard: clipboard.as_ref().map(|c| c.remote()),
        swap_ctrl: swap_ctrl.clone(),
    });
    let ctx = Arc::into_raw(shared.clone());
    let callbacks = GlideCallbacks {
        ctx: ctx as *mut c_void,
        on_event: Some(on_event),
        on_video: Some(on_video),
        on_cursor: Some(on_cursor),
        on_display_video: None,
    };
    let c = CString::new(config).unwrap_or_default();
    let session = unsafe { glide_connect(c.as_ptr(), callbacks) };
    glide.0.store(session, Ordering::Release);
    let audio = (cfg["sound"].as_str() != Some("OnRemote")).then(|| audio::Player::start(glide.clone()));
    drop(shared);
    Box::into_raw(Box::new(Conn {
        glide,
        shared: ctx,
        render,
        decoder: Some(decoder),
        audio,
        clipboard,
        swap_ctrl,
        seq: AtomicU16::new(0),
    }))
}

unsafe fn conn<'a>(c: *mut Conn) -> Option<&'a Conn> {
    unsafe { c.as_ref() }
}

/// glide-client's session, for the `glide_*` functions. Valid until `gn_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_session(c: *mut Conn) -> *mut GlideSession {
    unsafe { conn(c) }.map_or(std::ptr::null_mut(), |c| c.glide.get())
}

/// Puts the picture in a SwapChainPanel (its IUnknown). UI thread.
/// Returns an HRESULT.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_attach(c: *mut Conn, panel: *mut c_void) -> i32 {
    match unsafe { conn(c) } {
        Some(c) => c.render.attach(panel).map_or_else(|e| e.code().0, |_| 0),
        None => -1,
    }
}

/// The panel's size in pixels and its composition scale (pixels per DIP).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_resize(c: *mut Conn, width: u32, height: u32, scale_x: f32, scale_y: f32) {
    if let Some(c) = unsafe { conn(c) } {
        c.render.resize(width, height, scale_x, scale_y);
    }
}

/// Whether the window can be seen; nothing is drawn while it can't.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_visible(c: *mut Conn, visible: bool) {
    if let Some(c) = unsafe { conn(c) } {
        c.render.set_visible(visible);
    }
}

/// Pointer input at (x, y) pixels in the panel. kind: 0 move, 1 press,
/// 2 release; button as for `glide_mouse_button`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_pointer(c: *mut Conn, kind: u32, button: u8, x: f32, y: f32) {
    let Some(c) = (unsafe { conn(c) }) else { return };
    let s = c.glide.get();
    let Some((px, py)) = c.render.to_remote(x, y) else { return };
    unsafe {
        match kind {
            0 => {
                // seq 0 means "not counted" to the PC.
                let seq = c.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
                glide_mouse_move(s, px, py, seq);
            }
            1 => glide_mouse_button(s, button, true, px, py),
            _ => glide_mouse_button(s, button, false, px, py),
        }
    }
}

/// Sends the keyboard to the PC while `hwnd` is the foreground window
/// (`capture`), or stops. Lock keys are synchronised when it starts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_keyboard(c: *mut Conn, hwnd: isize, capture: bool) {
    if let Some(c) = unsafe { conn(c) } {
        if capture {
            keyboard::capture(c.glide.clone(), hwnd, c.swap_ctrl.clone());
        } else {
            keyboard::release(&c.glide);
        }
    }
}

/// Stops everything and frees the session. Not from inside a callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_close(c: *mut Conn) {
    if c.is_null() {
        return;
    }
    let mut c = unsafe { Box::from_raw(c) };
    keyboard::release(&c.glide);
    // Everything that calls into the session stops before it is freed.
    c.audio.take();
    c.clipboard.take();
    c.decoder.take();
    let session = c.glide.0.swap(std::ptr::null_mut(), Ordering::AcqRel);
    unsafe { glide_free(session) };
    // No callback runs any more: the cursors and the callbacks' state can go.
    drop(unsafe { Arc::from_raw(c.shared) });
}

/// Rendering statistics as JSON: frames drawn and the average time from
/// arrival to decoded and from decoded to presented, in ms, and the decoder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_stats(c: *mut Conn) -> *mut c_char {
    let Some(c) = (unsafe { conn(c) }) else { return std::ptr::null_mut() };
    let mut stats = c.render.stats();
    stats["decoder"] = c.decoder.as_ref().map(|d| d.name()).unwrap_or_default().into();
    out_string(stats.to_string())
}

/// Input to picture, for test runs: `n` times on a still picture, presses
/// `key` (a set-1 scancode) and times the first frame presented after it,
/// then presses `undo`. Blocks; returns JSON with the times in ms.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_probe(c: *mut Conn, n: u32, key: u16, undo: u16) -> *mut c_char {
    let Some(c) = (unsafe { conn(c) }) else { return std::ptr::null_mut() };
    let s = c.glide.get();
    let tap = |sc: u16| unsafe {
        glide_key(s, sc, true);
        glide_key(s, sc, false);
    };
    let mut times = Vec::new();
    for _ in 0..n {
        if !c.render.wait_still(Duration::from_millis(1500), Duration::from_secs(10)) {
            break;
        }
        let before = c.render.presented();
        let t = Instant::now();
        tap(key);
        while c.render.presented() == before && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_micros(250));
        }
        if c.render.presented() != before {
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        c.render.wait_still(Duration::from_millis(1500), Duration::from_secs(10));
        tap(undo);
    }
    times.sort_by(f64::total_cmp);
    let pick = |i: usize| times.get(i).copied().unwrap_or(0.0);
    out_string(
        serde_json::json!({
            "presses": times.len(),
            "min_ms": pick(0),
            "median_ms": pick(times.len() / 2),
            "max_ms": times.last().copied().unwrap_or(0.0),
        })
        .to_string(),
    )
}

/// The `os` this computer reports to PCs ("Windows 11 Pro 24H2").
#[unsafe(no_mangle)]
pub extern "C" fn gn_os_name() -> *mut c_char {
    out_string(system::os_name())
}

/// Whether this computer decodes HEVC, 8- and 10-bit, in hardware.
#[unsafe(no_mangle)]
pub extern "C" fn gn_hevc_supported() -> bool {
    mf::hevc_supported()
}

/// Encrypts `text` for this Windows user (DPAPI); base64, or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_protect(text: *const c_char) -> *mut c_char {
    system::protect(&cstr(text)).map_or(std::ptr::null_mut(), out_string)
}

/// Decrypts what `gn_protect` returned; null when it can't.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_unprotect(b64: *const c_char) -> *mut c_char {
    system::unprotect(&cstr(b64)).map_or(std::ptr::null_mut(), out_string)
}

/// Writes this library's and glide-client's log to `dir` (a file a day).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_log_to(dir: *const c_char) {
    system::log_to(&cstr(dir));
}

/// Saves a PNG of what `hwnd` shows on screen (test runs).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_screenshot(hwnd: isize, path: *const c_char) -> bool {
    system::screenshot(hwnd, &cstr(path)).map_err(|e| tracing::warn!("screenshot: {e:#}")).is_ok()
}

/// A line from the app, in the same log as everything else.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_log(message: *const c_char) {
    tracing::info!(target: "glide_connect", "{}", cstr(message));
}

/// The refresh rate of the screen `hwnd` is on, in Hz.
#[unsafe(no_mangle)]
pub extern "C" fn gn_refresh_rate(hwnd: isize) -> u32 {
    system::refresh_hz(hwnd)
}

/// Leaves `hwnd` out of screen captures (test runs that reach a PC on the
/// same desktop, which would otherwise film its own picture).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_exclude_from_capture(hwnd: isize, exclude: bool) {
    system::exclude_from_capture(hwnd, exclude);
}

/// Looks for a newer Glide Connect on `relay`: the signed manifest as JSON
/// when there is one, "{}" when this is the latest, null when the check
/// failed. Blocks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_update_check(relay: *const c_char) -> *mut c_char {
    match update::check(&cstr(relay)) {
        Ok(Some(m)) => out_string(m),
        Ok(None) => out_string("{}".into()),
        Err(e) => {
            tracing::info!("update check: {e:#}");
            std::ptr::null_mut()
        }
    }
}

/// Downloads the installer a manifest from `gn_update_check` names to
/// `path` and checks it against the manifest. Blocks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gn_update_download(manifest_json: *const c_char, path: *const c_char) -> bool {
    update::download(&cstr(manifest_json), &cstr(path)).map_err(|e| tracing::warn!("update download: {e:#}")).is_ok()
}
