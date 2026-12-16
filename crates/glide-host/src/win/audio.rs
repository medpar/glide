//! The PC's sound: WASAPI loopback of the default output device, converted
//! to 48 kHz stereo and sent as 10 ms Opus packets. Pure silence isn't sent.
//! Loopback hears the mix before Windows applies the output's mute, so the
//! mute is read here and a muted PC sends nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use glide_core::audio::{CHANNELS, Encoder, FRAME, SAMPLE_RATE};
use tracing::{info, warn};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};

use super::engine::Emit;
use crate::engine::AgentEvent;

const PACKET: usize = FRAME * CHANNELS;
const BUFFER_SILENT: u32 = 2;

/// Streams audio until dropped.
pub struct AudioStream {
    stop: Arc<AtomicBool>,
}

impl AudioStream {
    pub fn start(emit: Emit) -> AudioStream {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let spawned = std::thread::Builder::new().name("audio".into()).spawn(move || {
            let mut mm_task = 0u32;
            let mm_handle = unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut mm_task).ok()
            };
            let Some(mut enc) = Encoder::new(128_000) else {
                if let Some(h) = mm_handle {
                    unsafe { let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(h); }
                }
                return;
            };
            let mut seq = 0u32;
            let mut last_error = String::new();
            let mut backoff = Duration::from_secs(2);
            while !flag.load(Ordering::Relaxed) {
                let started = Instant::now();
                if let Err(e) = unsafe { capture(&flag, &emit, &mut enc, &mut seq) } {
                    let msg = format!("{e:#}");
                    if msg != last_error {
                        warn!("audio capture: {msg}");
                        last_error = msg;
                    }
                    // No output device, or it changed: look again, less often while it keeps failing.
                    backoff = if started.elapsed() > Duration::from_secs(10) { Duration::from_secs(2) } else { (backoff * 2).min(Duration::from_secs(30)) };
                    let until = Instant::now() + backoff;
                    while Instant::now() < until {
                        if flag.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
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

#[derive(Clone, Copy, Debug)]
struct Format {
    channels: usize,
    rate: u32,
    float: bool,
    bits: u16,
    block: usize,
}

unsafe fn read_format(p: *const WAVEFORMATEX) -> Result<Format> {
    let f = unsafe { std::ptr::read_unaligned(p) };
    let tag = f.wFormatTag;
    let float = match tag {
        3 => true,
        1 => false,
        // WAVE_FORMAT_EXTENSIBLE: the sub-format GUID starts 24 bytes in.
        0xFFFE => (unsafe { std::ptr::read_unaligned((p as *const u8).add(24) as *const u32) }) == 3,
        t => bail!("unsupported audio format {t:#x}"),
    };
    let fmt = Format {
        channels: f.nChannels as usize,
        rate: f.nSamplesPerSec,
        float,
        bits: f.wBitsPerSample,
        block: f.nBlockAlign as usize,
    };
    if fmt.channels == 0 || fmt.block == 0 || !matches!((fmt.float, fmt.bits), (true, 32) | (false, 16 | 24 | 32)) {
        bail!("unsupported audio format {fmt:?}");
    }
    Ok(fmt)
}

/// Appends interleaved stereo samples converted from the device format.
unsafe fn to_stereo(fmt: &Format, data: *const u8, frames: usize, out: &mut Vec<f32>) {
    let sample = |frame: *const u8, c: usize| -> f32 {
        unsafe {
            match (fmt.float, fmt.bits) {
                (true, _) => std::ptr::read_unaligned(frame.add(c * 4) as *const f32),
                (false, 16) => std::ptr::read_unaligned(frame.add(c * 2) as *const i16) as f32 / 32768.0,
                (false, 24) => {
                    let p = frame.add(c * 3);
                    let v = ((*p as i32) << 8) | ((*p.add(1) as i32) << 16) | ((*p.add(2) as i32) << 24);
                    (v >> 8) as f32 / 8_388_608.0
                }
                _ => std::ptr::read_unaligned(frame.add(c * 4) as *const i32) as f32 / 2_147_483_648.0,
            }
        }
    };
    for i in 0..frames {
        let frame = unsafe { data.add(i * fmt.block) };
        let (l, r) = match fmt.channels {
            1 => {
                let m = sample(frame, 0);
                (m, m)
            }
            2 => (sample(frame, 0), sample(frame, 1)),
            // Surround: front pair plus the centre channel, where dialogue lives.
            _ => {
                let c = sample(frame, 2) * 0.707;
                ((sample(frame, 0) + c) * 0.7, (sample(frame, 1) + c) * 0.7)
            }
        };
        out.push(l);
        out.push(r);
    }
}

/// Linear resampler to 48 kHz, used only when Windows can't convert for us.
struct Resampler {
    step: f64,
    pos: f64,
    prev: (f32, f32),
}

impl Resampler {
    fn new(rate: u32) -> Resampler {
        Resampler { step: rate as f64 / SAMPLE_RATE as f64, pos: 0.0, prev: (0.0, 0.0) }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        // Index 0 is the last sample of the previous block, k >= 1 is input[k - 1].
        let at = |k: usize| if k == 0 { self.prev } else { (input[2 * (k - 1)], input[2 * (k - 1) + 1]) };
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            out.push(a.0 + (b.0 - a.0) * t);
            out.push(a.1 + (b.1 - a.1) * t);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = (input[2 * (n - 1)], input[2 * (n - 1) + 1]);
    }
}

unsafe fn device_id(device: &IMMDevice) -> String {
    unsafe {
        match device.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

/// Picks the default playback endpoint, never capturing from a virtual
/// microphone cable (which would echo the Mac's own microphone back to it).
unsafe fn pick_output_device(devices: &IMMDeviceEnumerator) -> Result<IMMDevice> {
    unsafe {
        if let Ok(def) = devices.GetDefaultAudioEndpoint(eRender, eConsole) {
            let name = super::devices::name_of(&def);
            if !super::devices::is_cable_render(&name) {
                return Ok(def);
            }
            warn!("audio capture: skipping virtual cable default speaker '{name}'");
        }
        let all = super::devices::endpoints(devices, eRender);
        for (id, name) in all {
            if !super::devices::is_cable_render(&name) {
                return Ok(devices.GetDevice(&windows::core::HSTRING::from(id))?);
            }
        }
        bail!("no real audio output device found")
    }
}

unsafe fn capture(stop: &AtomicBool, emit: &Emit, enc: &mut Encoder, seq: &mut u32) -> Result<()> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = pick_output_device(&devices)?;
        let id = device_id(&device);
        let volume: Option<IAudioEndpointVolume> = device.Activate(CLSCTX_ALL, None).ok();
        let is_muted = || volume.as_ref().is_some_and(|v| v.GetMute().is_ok_and(|m| m.as_bool()));
        let mut muted = is_muted();
        let mut last_mute_check = Instant::now();

        // Prefer letting Windows convert to 48 kHz stereo float.
        let want = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let buffer_100ns = 2_000_000; // 200 ms, so a stalled thread doesn't lose audio
        let mut client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let converted = client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                buffer_100ns,
                0,
                &want,
                None,
            )
            .is_ok();
        let fmt = if converted {
            Format { channels: 2, rate: SAMPLE_RATE, float: true, bits: 32, block: 8 }
        } else {
            client = device.Activate(CLSCTX_ALL, None)?;
            let mix = client.GetMixFormat()?;
            let fmt = read_format(mix);
            let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, buffer_100ns, 0, mix, None);
            CoTaskMemFree(Some(mix as *const _));
            r?;
            fmt?
        };
        info!("audio capture started ({fmt:?}, converted by Windows: {converted}, muted: {muted})");
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;

        let mut resampler = (fmt.rate != SAMPLE_RATE).then(|| Resampler::new(fmt.rate));
        let mut conv = Vec::with_capacity(PACKET * 4);
        let mut pending: Vec<f32> = Vec::with_capacity(PACKET * 4);
        let mut last_data = Instant::now();
        let mut last_device_check = Instant::now();
        // Keep sending packets for 500 ms after speech pauses so brief gaps
        // between words in a call never starve the Mac's jitter buffer.
        const SILENCE_HANGOVER: u32 = 50;
        let mut silent_run = SILENCE_HANGOVER;
        let result = loop {
            if stop.load(Ordering::Relaxed) {
                break Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
            if last_mute_check.elapsed() >= Duration::from_millis(100) {
                last_mute_check = Instant::now();
                let now = is_muted();
                if now != muted {
                    info!("audio capture: the PC's sound is {}", if now { "muted" } else { "on" });
                    muted = now;
                }
            }
            loop {
                let size = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) => return Err(e.into()),
                };
                if size == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                conv.clear();
                if muted || flags & BUFFER_SILENT != 0 || data.is_null() {
                    conv.resize(frames as usize * CHANNELS, 0.0);
                } else {
                    to_stereo(&fmt, data, frames as usize, &mut conv);
                }
                capture.ReleaseBuffer(frames)?;
                match &mut resampler {
                    Some(r) => r.process(&conv, &mut pending),
                    None => pending.extend_from_slice(&conv),
                }
                last_data = Instant::now();
            }
            // After a pause, pad and send the tail instead of holding it back.
            if !pending.is_empty() && pending.len() < PACKET && last_data.elapsed() > Duration::from_millis(20) {
                pending.resize(PACKET, 0.0);
            }
            let mut start = 0;
            while pending.len() - start >= PACKET {
                let pkt = &pending[start..start + PACKET];
                start += PACKET;
                let silent = pkt.iter().all(|&v| v == 0.0);
                if silent {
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
            // Follow the user switching output devices (ignoring virtual mic cables).
            if last_device_check.elapsed() > Duration::from_secs(2) {
                last_device_check = Instant::now();
                let now = pick_output_device(&devices).map(|d| device_id(&d)).unwrap_or_default();
                if now != id {
                    break Err(anyhow::anyhow!("default output device changed"));
                }
            }
        };
        let _ = client.Stop();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_44k1() {
        let mut r = Resampler::new(44_100);
        let input: Vec<f32> = (0..441 * 2).map(|i| (i / 2) as f32).collect();
        let mut out = Vec::new();
        r.process(&input, &mut out);
        r.process(&input, &mut out);
        let frames = out.len() / 2;
        assert!((958..=962).contains(&frames), "{frames}");
    }
}
