//! The PC's sound through WASAPI, shared mode, on its own thread. When the
//! device mixes 48 kHz float (the usual case) the stream asks for a period
//! of about 5 ms (IAudioClient3); otherwise Windows converts a 10 ms one.
//! Each period pulls glide-client's jitter buffer (`glide_audio_pull`),
//! which never blocks. A device that goes away (headphones unplugged, a new
//! default) is picked up again.

use super::Glide;
use anyhow::{Context, Result};
use glide_client::ffi::glide_audio_pull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject};
use windows::core::{Interface, w};

const RATE: u32 = 48_000;
/// About 5 ms at 48 kHz.
const PERIOD_FRAMES: u32 = 240;

pub struct Player {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Player {
    pub fn start(glide: Arc<Glide>) -> Player {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("glide-audio".into())
            .spawn(move || {
                let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let mut task = 0u32;
                let _ = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) };
                let mut said = String::new();
                while !s.load(Ordering::Relaxed) {
                    if let Err(e) = play(&glide, &s) {
                        let e = format!("{e:#}");
                        if e != said {
                            tracing::info!("sound: {e}");
                            said = e;
                        }
                        for _ in 0..20 {
                            if s.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .expect("audio thread");
        Player { stop, thread: Some(thread) }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// 48 kHz float stereo, which Windows converts to the device's format.
fn stereo_float() -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Whether the device mixes 48 kHz 32-bit float, so we can write it as is.
fn is_float_48k(mix: *const WAVEFORMATEX) -> bool {
    let f = unsafe { std::ptr::read_unaligned(mix) };
    let float = match f.wFormatTag as u32 {
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_EXTENSIBLE => {
            let x = unsafe { std::ptr::read_unaligned(mix as *const WAVEFORMATEXTENSIBLE) };
            let sub = x.SubFormat;
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        }
        _ => false,
    };
    float && f.wBitsPerSample == 32 && f.nSamplesPerSec == RATE && f.nChannels >= 2
}

/// Plays until `stop`, or fails (no device, device gone).
fn play(glide: &Glide, stop: &AtomicBool) -> Result<()> {
    let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.context("no speakers")?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let mix = unsafe { client.GetMixFormat()? };
    let own = stereo_float();
    let result = (|| -> Result<u16> {
        if is_float_48k(mix) {
            let channels = unsafe { std::ptr::read_unaligned(mix) }.nChannels;
            if let Ok(c3) = client.cast::<IAudioClient3>() {
                let (mut default, mut fundamental, mut min, mut max) = (0, 0, 0, 0);
                unsafe { c3.GetSharedModeEnginePeriod(mix, &mut default, &mut fundamental, &mut min, &mut max)? };
                let fundamental = fundamental.max(1);
                let period = PERIOD_FRAMES.div_ceil(fundamental) * fundamental;
                let period = period.clamp(min, default.max(min));
                unsafe { c3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, mix, None)? };
            } else {
                unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 100_000, 0, mix, None)? };
            }
            Ok(channels)
        } else {
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 100_000, 0, &own.Format, None)? };
            Ok(2)
        }
    })();
    unsafe { CoTaskMemFree(Some(mix as *const _)) };
    let channels = result? as usize;

    let event = Event(unsafe { CreateEventW(None, false, false, None)? });
    unsafe { client.SetEventHandle(event.0)? };
    let render: IAudioRenderClient = unsafe { client.GetService()? };
    let size = unsafe { client.GetBufferSize()? };
    let mut left = vec![0f32; size as usize];
    let mut right = vec![0f32; size as usize];
    unsafe { client.Start()? };
    let r = (|| -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            unsafe { WaitForSingleObject(event.0, 200) };
            let n = size - unsafe { client.GetCurrentPadding()? };
            if n == 0 {
                continue;
            }
            let s = glide.get();
            let data = unsafe { render.GetBuffer(n)? } as *mut f32;
            let out = unsafe { std::slice::from_raw_parts_mut(data, n as usize * channels) };
            let (l, r) = (&mut left[..n as usize], &mut right[..n as usize]);
            if s.is_null() {
                l.fill(0.0);
                r.fill(0.0);
            } else {
                unsafe { glide_audio_pull(s, l.as_mut_ptr(), r.as_mut_ptr(), n) };
            }
            for (i, frame) in out.chunks_exact_mut(channels).enumerate() {
                frame[0] = l[i];
                frame[1] = r[i];
                frame[2..].fill(0.0);
            }
            unsafe { render.ReleaseBuffer(n, 0)? };
        }
        Ok(())
    })();
    unsafe {
        let _ = client.Stop();
    }
    r
}
