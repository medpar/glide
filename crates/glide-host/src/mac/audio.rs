//! The Mac's sound: ScreenCaptureKit hears what apps play (not this
//! process), 48 kHz stereo, sent as 10 ms Opus packets. Pure silence isn't
//! sent. It hears apps before the output's mute, so the mute is read here
//! and a muted Mac sends nothing, as on Windows.

use super::capture::Stream;
use super::engine::Emit;
use crate::engine::AgentEvent;
use glide_core::audio::{CHANNELS, Encoder, FRAME};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const PACKET: usize = FRAME * CHANNELS;
/// Packets still sent after the sound stops (500 ms), so short pauses
/// between words never starve the viewer's jitter buffer.
const SILENCE_HANGOVER: u32 = 50;

/// Streams the Mac's sound until dropped.
pub struct AudioStream {
    stop: Arc<AtomicBool>,
}

impl AudioStream {
    pub fn start(display: CGDirectDisplayID, emit: Emit) -> AudioStream {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let spawned = std::thread::Builder::new().name("audio".into()).spawn(move || {
            let Some(enc) = Encoder::new(128_000) else { return };
            let packer = Arc::new(Mutex::new(Packer::new(enc, emit)));
            let mut backoff = Duration::from_secs(2);
            let mut last_error = String::new();
            while !flag.load(Ordering::Relaxed) {
                let p = packer.clone();
                let started = Instant::now();
                let result = Stream::audio(display, Box::new(move |sample| p.lock().unwrap().push(sample)));
                match result {
                    Ok(stream) => {
                        info!("sound capture started");
                        while !flag.load(Ordering::Relaxed) && stream.stopped().is_none() {
                            std::thread::sleep(Duration::from_millis(100));
                            packer.lock().unwrap().check_mute();
                        }
                        if let Some(why) = stream.stopped() {
                            warn!("sound capture stopped: {why}");
                        }
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if msg != last_error {
                            warn!("sound capture: {msg}");
                            last_error = msg;
                        }
                    }
                }
                // Look again, less often while it keeps failing.
                backoff = if started.elapsed() > Duration::from_secs(10) { Duration::from_secs(2) } else { (backoff * 2).min(Duration::from_secs(30)) };
                let until = Instant::now() + backoff;
                while Instant::now() < until && !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        if let Err(e) = spawned {
            warn!("audio thread: {e}");
        }
        AudioStream { stop }
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Cuts the sound into 10 ms packets and sends them.
struct Packer {
    enc: Encoder,
    emit: Emit,
    pending: Vec<f32>,
    seq: u32,
    silent_run: u32,
    muted: bool,
    warned: bool,
}

impl Packer {
    fn new(enc: Encoder, emit: Emit) -> Packer {
        Packer { enc, emit, pending: Vec::with_capacity(PACKET * 8), seq: 0, silent_run: SILENCE_HANGOVER, muted: output_muted(), warned: false }
    }

    fn check_mute(&mut self) {
        let now = output_muted();
        if now != self.muted {
            info!("sound capture: the Mac's sound is {}", if now { "muted" } else { "on" });
            self.muted = now;
        }
    }

    fn push(&mut self, sample: &CMSampleBuffer) {
        let start = self.pending.len();
        if let Err(e) = read_stereo(sample, &mut self.pending) {
            if !self.warned {
                warn!("sound capture: {e}");
                self.warned = true;
            }
            return;
        }
        if self.muted {
            self.pending[start..].fill(0.0);
        }
        let mut at = 0;
        while self.pending.len() - at >= PACKET {
            let pkt = &self.pending[at..at + PACKET];
            at += PACKET;
            if pkt.iter().all(|&v| v == 0.0) {
                if self.silent_run >= SILENCE_HANGOVER {
                    continue;
                }
                self.silent_run += 1;
            } else {
                self.silent_run = 0;
            }
            if let Some(data) = self.enc.encode(pkt) {
                (self.emit)(AgentEvent::Audio { seq: self.seq, data });
                self.seq = self.seq.wrapping_add(1);
            }
        }
        self.pending.drain(..at);
    }
}

/// Appends a sample buffer's audio as interleaved stereo f32.
/// ScreenCaptureKit delivers 32-bit float, one buffer per channel.
fn read_stereo(sample: &CMSampleBuffer, out: &mut Vec<f32>) -> Result<(), String> {
    const FLOAT: u32 = 1; // kAudioFormatFlagIsFloat
    const NON_INTERLEAVED: u32 = 1 << 5; // kAudioFormatFlagIsNonInterleaved
    // SAFETY: CoreMedia getters on a valid sample buffer.
    let format = unsafe { sample.format_description() }.ok_or("a sample without a format")?;
    let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format) };
    // SAFETY: CoreMedia returns a pointer into the format description, or null.
    let asbd = unsafe { asbd.as_ref() }.ok_or("a sample that isn't sound")?;
    let (flags, bits, channels) = (asbd.mFormatFlags, asbd.mBitsPerChannel, asbd.mChannelsPerFrame as usize);
    if flags & FLOAT == 0 || bits != 32 || channels == 0 {
        return Err(format!("unexpected sample format (flags {flags:#x}, {bits} bits, {channels} channels)"));
    }
    // First the size of the buffer list CoreMedia needs, then the list.
    let mut needed = 0usize;
    // SAFETY: only the size is asked for.
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(&mut needed, std::ptr::null_mut(), 0, None, None, 0, std::ptr::null_mut())
    };
    if status != 0 || needed == 0 {
        return Err(format!("no sound in the sample ({status})"));
    }
    let mut list = vec![0u64; needed.div_ceil(8)];
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: `list` holds `needed` bytes, 8-byte aligned; the retained block is released below.
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            list.as_mut_ptr().cast(),
            needed,
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block,
        )
    };
    if status != 0 {
        return Err(format!("reading the sound failed ({status})"));
    }
    let list = list.as_ptr() as *const AudioBufferList;
    // SAFETY: CoreMedia filled in the list; its buffers point into `block`, alive until released.
    let result = unsafe {
        let n = (*list).mNumberBuffers as usize;
        let buffers = std::slice::from_raw_parts(std::ptr::addr_of!((*list).mBuffers) as *const AudioBuffer, n);
        let floats = |b: &AudioBuffer| {
            if b.mData.is_null() { &[][..] } else { std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4) }
        };
        if flags & NON_INTERLEAVED != 0 && n >= 1 {
            let left = floats(&buffers[0]);
            let right = if n >= 2 { floats(&buffers[1]) } else { left };
            for (l, r) in left.iter().zip(right) {
                out.extend_from_slice(&[*l, *r]);
            }
            Ok(())
        } else if n == 1 {
            for frame in floats(&buffers[0]).chunks_exact(channels) {
                out.extend_from_slice(&[frame[0], frame[if channels > 1 { 1 } else { 0 }]]);
            }
            Ok(())
        } else {
            Err(format!("unexpected buffer layout ({n} buffers, flags {flags:#x})"))
        }
    };
    if !block.is_null() {
        // SAFETY: the block buffer CoreMedia retained for us.
        unsafe { objc2_core_foundation::CFRetained::from_raw(std::ptr::NonNull::new_unchecked(block)) };
    }
    result
}

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(id: u32, address: *const PropertyAddress, qualifier_size: u32, qualifier: *const c_void, size: *mut u32, data: *mut c_void) -> i32;
}

/// Whether the default output (speakers, headphones) is muted.
fn output_muted() -> bool {
    const SYSTEM: u32 = 1; // kAudioObjectSystemObject
    let fourcc = |s: &[u8; 4]| u32::from_be_bytes(*s);
    let get = |id: u32, selector: u32, scope: u32| -> Option<u32> {
        let address = PropertyAddress { selector, scope, element: 0 };
        let mut value = 0u32;
        let mut size = 4u32;
        // SAFETY: a 4-byte value for 4-byte properties.
        let r = unsafe { AudioObjectGetPropertyData(id, &address, 0, std::ptr::null(), &mut size, (&mut value as *mut u32).cast()) };
        (r == 0).then_some(value)
    };
    let Some(device) = get(SYSTEM, fourcc(b"dOut"), fourcc(b"glob")) else { return false };
    get(device, fourcc(b"mute"), fourcc(b"outp")) == Some(1)
}
