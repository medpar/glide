//! The computer's sound: what plays on the default output, captured from its
//! monitor through PipeWire (which converts it to 48 kHz stereo), sent as
//! 10 ms Opus packets. Pure silence isn't sent, and nothing is while the
//! output is muted.

use super::engine::Emit;
use super::notify::Notify;
use super::pw::{self, Builder, Pod, PwBuffer};
use crate::engine::AgentEvent;
use anyhow::{Result, bail};
use glide_core::audio::{CHANNELS, Encoder, FRAME, SAMPLE_RATE};
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const PACKET: usize = FRAME * CHANNELS;
/// Keep sending for 500 ms after the sound pauses, so short gaps never
/// starve the Mac's jitter buffer.
const SILENCE_HANGOVER: u32 = 50;

/// Streams the sound until dropped.
pub struct AudioStream {
    stop: Arc<AtomicBool>,
}

impl AudioStream {
    pub fn start(emit: Emit) -> AudioStream {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let spawned = std::thread::Builder::new().name("audio".into()).spawn(move || {
            let Some(mut enc) = Encoder::new(128_000) else { return };
            let mut seq = 0u32;
            let mut last_error = String::new();
            let mut backoff = Duration::from_secs(2);
            while !flag.load(Ordering::Relaxed) {
                let started = Instant::now();
                if let Err(e) = capture(&flag, &emit, &mut enc, &mut seq) {
                    let msg = format!("{e:#}");
                    if msg != last_error {
                        warn!("sound: {msg}");
                        last_error = msg;
                    }
                    backoff = if started.elapsed() > Duration::from_secs(10) { Duration::from_secs(2) } else { (backoff * 2).min(Duration::from_secs(30)) };
                    let until = Instant::now() + backoff;
                    while Instant::now() < until && !flag.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
        if let Err(e) = spawned {
            warn!("sound thread: {e}");
        }
        AudioStream { stop }
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Shared {
    stream: AtomicPtr<c_void>,
    samples: Mutex<Vec<f32>>,
    failed: Mutex<Option<String>>,
    wake: Notify,
}

static EVENTS: pw::StreamEvents = pw::StreamEvents {
    version: pw::STREAM_EVENTS_VERSION,
    destroy: None,
    state_changed: Some(on_state),
    control_info: None,
    io_changed: None,
    param_changed: None,
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_process),
    drained: None,
    command: None,
    trigger_done: None,
};

fn shared<'a>(data: *mut c_void) -> &'a Shared {
    unsafe { &*(data as *const Shared) }
}

unsafe extern "C" fn on_state(data: *mut c_void, _old: c_int, new: c_int, error: *const c_char) {
    if new == pw::STATE_ERROR {
        let sh = shared(data);
        let why = if error.is_null() { "the stream failed".into() } else { unsafe { std::ffi::CStr::from_ptr(error) }.to_string_lossy().into_owned() };
        *sh.failed.lock().unwrap() = Some(why);
        sh.wake.bump();
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    let sh = shared(data);
    let raw = sh.stream.load(Ordering::Acquire);
    loop {
        let b: *mut PwBuffer = pw::dequeue(raw);
        if b.is_null() {
            break;
        }
        unsafe {
            let sb = (*b).buffer;
            if (*sb).n_datas > 0 && !(*sb).datas.is_null() {
                let d = &*(*sb).datas;
                if !d.data.is_null() && !d.chunk.is_null() {
                    let c = &*d.chunk;
                    let offset = (c.offset % d.maxsize.max(1)) as usize;
                    let size = (c.size as usize).min(d.maxsize as usize - offset);
                    let floats = std::slice::from_raw_parts((d.data as *const u8).add(offset) as *const f32, size / 4);
                    let mut s = sh.samples.lock().unwrap();
                    // Never more than a second behind.
                    if s.len() < SAMPLE_RATE as usize * CHANNELS {
                        s.extend_from_slice(floats);
                    }
                }
            }
        }
        pw::queue(raw, b);
    }
    sh.wake.bump();
}

fn format() -> Pod {
    Builder::object(pw::OBJECT_FORMAT, pw::PARAM_ENUM_FORMAT, |b| {
        b.prop(pw::FORMAT_MEDIA_TYPE).id(pw::MEDIA_AUDIO);
        b.prop(pw::FORMAT_MEDIA_SUBTYPE).id(pw::SUBTYPE_RAW);
        b.prop(pw::AUDIO_FORMAT).id(pw::AUDIO_F32_LE);
        b.prop(pw::AUDIO_RATE).int(SAMPLE_RATE as i32);
        b.prop(pw::AUDIO_CHANNELS).int(CHANNELS as i32);
        b.prop(pw::AUDIO_POSITION).array(pw::T_ID, &[pw::CHANNEL_FL, pw::CHANNEL_FR]);
    })
}

/// Sets the flag when dropped.
struct Defer(Arc<AtomicBool>);

impl Drop for Defer {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Whether the default output is muted, as WirePlumber says.
fn muted() -> bool {
    std::process::Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .ok()
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("[MUTED]"))
}

fn capture(stop: &AtomicBool, emit: &Emit, enc: &mut Encoder, seq: &mut u32) -> Result<()> {
    let lp = pw::Loop::new("glide-sound")?;
    let sh = Shared { stream: AtomicPtr::new(std::ptr::null_mut()), samples: Mutex::new(Vec::new()), failed: Mutex::new(None), wake: Notify::default() };
    let latency = format!("{FRAME}/{SAMPLE_RATE}");
    let props = [
        ("media.type", "Audio"),
        ("media.category", "Capture"),
        ("media.role", "Music"),
        ("stream.capture.sink", "true"),
        ("node.name", "glide-sound"),
        ("node.description", "Glide"),
        ("node.latency", latency.as_str()),
    ];
    let stream = pw::Stream::new(&lp, "glide-sound", &props, &EVENTS, sh)?;
    stream.data().stream.store(stream.raw(), Ordering::Release);
    stream.connect(pw::ID_ANY, pw::STREAM_FLAG_AUTOCONNECT | pw::STREAM_FLAG_MAP_BUFFERS, &[format()])?;
    // WirePlumber is asked once a second, off this thread (it takes a few ms).
    let mute = Arc::new(AtomicBool::new(muted()));
    let done = Arc::new(AtomicBool::new(false));
    let (m2, d2) = (mute.clone(), done.clone());
    let _ = std::thread::Builder::new().name("sound-mute".into()).spawn(move || {
        while !d2.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(1));
            m2.store(muted(), Ordering::Relaxed);
        }
    });
    let _done = Defer(done);
    let mut is_muted = mute.load(Ordering::Relaxed);
    info!("sound: capturing the default output{}", if is_muted { " (muted)" } else { "" });
    let mut pending: Vec<f32> = Vec::with_capacity(PACKET * 8);
    let mut last_data = Instant::now();
    let mut silent_run = SILENCE_HANGOVER;
    let sh = stream.data();
    while !stop.load(Ordering::Relaxed) {
        let seen = sh.wake.seen();
        if let Some(why) = sh.failed.lock().unwrap().take() {
            bail!("{why}");
        }
        let now = mute.load(Ordering::Relaxed);
        if now != is_muted {
            info!("sound: the output is {}", if now { "muted" } else { "on" });
            is_muted = now;
        }
        let fresh = std::mem::take(&mut *sh.samples.lock().unwrap());
        if !fresh.is_empty() {
            last_data = Instant::now();
            if is_muted {
                pending.resize(pending.len() + fresh.len(), 0.0);
            } else {
                pending.extend_from_slice(&fresh);
            }
        }
        // After a pause, pad and send the tail instead of holding it back.
        if !pending.is_empty() && pending.len() < PACKET && last_data.elapsed() > Duration::from_millis(20) {
            pending.resize(PACKET, 0.0);
        }
        let mut start = 0;
        while pending.len() - start >= PACKET {
            let pkt = &pending[start..start + PACKET];
            start += PACKET;
            if pkt.iter().all(|&v| v == 0.0) {
                if silent_run >= SILENCE_HANGOVER {
                    continue;
                }
                silent_run += 1;
            } else {
                silent_run = 0;
            }
            if let Some(data) = enc.encode(pkt) {
                emit(AgentEvent::Audio { seq: *seq, data });
                *seq = seq.wrapping_add(1);
            }
        }
        pending.drain(..start);
        sh.wake.wait(seen, Duration::from_millis(10));
    }
    drop(stream);
    drop(lp);
    Ok(())
}
