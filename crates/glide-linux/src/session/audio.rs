//! The PC's sound: Opus packets decoded into the jitter buffer, which the
//! sound server pulls from 10 ms at a time through GStreamer
//! (`appsrc ! audioconvert ! pulsesink`, PipeWire's or PulseAudio's).

use glide_core::audio::{CHANNELS, Decoder, FRAME, JitterBuffer, SAMPLE_RATE};
use gst::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub struct Output {
    decoder: Mutex<Option<Decoder>>,
    buffer: Arc<Mutex<JitterBuffer>>,
    pipeline: gst::Pipeline,
    pub packets: AtomicU64,
    flush_armed: AtomicBool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AudioStats {
    pub packets: u64,
    pub played_ms: u64,
    pub underruns: u64,
}

fn sink() -> Option<gst::Element> {
    if let Ok(desc) = std::env::var("GLIDE_AUDIO_SINK") {
        return gst::parse::bin_from_description(&desc, true).ok().map(|b| b.upcast());
    }
    if let Ok(s) = gst::ElementFactory::make("pulsesink").build() {
        // About 40 ms in the sound server, written 10 ms at a time.
        s.set_property("buffer-time", 40_000i64);
        s.set_property("latency-time", 10_000i64);
        s.set_property_from_str("client-name", "Glide");
        return Some(s);
    }
    gst::ElementFactory::make("autoaudiosink").build().ok()
}

impl Output {
    pub fn start() -> Option<Arc<Output>> {
        let buffer = Arc::new(Mutex::new(JitterBuffer::new()));
        let caps: gst::Caps =
            format!("audio/x-raw,format=F32LE,layout=interleaved,rate={SAMPLE_RATE},channels={CHANNELS}").parse().ok()?;
        let bytes_per_packet = (FRAME * CHANNELS * 4) as u64;
        let src = gst_app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .is_live(false)
            .block(false)
            .max_bytes(bytes_per_packet)
            .build();
        let convert = gst::ElementFactory::make("audioconvert").build().ok()?;
        let resample = gst::ElementFactory::make("audioresample").build().ok()?;
        let sink = sink()?;
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([src.upcast_ref::<gst::Element>(), &convert, &resample, &sink]).ok()?;
        gst::Element::link_many([src.upcast_ref::<gst::Element>(), &convert, &resample, &sink]).ok()?;
        let jb = buffer.clone();
        let mut n: u64 = 0;
        let mut left = vec![0f32; FRAME];
        let mut right = vec![0f32; FRAME];
        src.set_callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data(move |src, _| {
                    jb.lock().unwrap().pull(&mut left, &mut right);
                    let mut data = Vec::with_capacity(FRAME * CHANNELS * 4);
                    for i in 0..FRAME {
                        data.extend_from_slice(&left[i].to_le_bytes());
                        data.extend_from_slice(&right[i].to_le_bytes());
                    }
                    let mut buf = gst::Buffer::from_mut_slice(data);
                    if let Some(b) = buf.get_mut() {
                        let per = gst::ClockTime::from_nseconds(FRAME as u64 * 1_000_000_000 / SAMPLE_RATE as u64);
                        b.set_pts(per * n);
                        b.set_duration(per);
                    }
                    n += 1;
                    let _ = src.push_buffer(buf);
                })
                .build(),
        );
        if let Some(bus) = pipeline.bus() {
            bus.set_sync_handler(|_, msg| {
                if let gst::MessageView::Error(e) = msg.view() {
                    eprintln!("glide: sound: {}", e.error());
                }
                gst::BusSyncReply::Drop
            });
        }
        if pipeline.set_state(gst::State::Playing).is_err() {
            eprintln!("glide: sound: no output device");
            let _ = pipeline.set_state(gst::State::Null);
            return None;
        }
        Some(Arc::new(Output {
            decoder: Mutex::new(None),
            buffer,
            pipeline,
            packets: AtomicU64::new(0),
            flush_armed: AtomicBool::new(false),
        }))
    }

    /// One Opus packet from the PC (network thread).
    pub fn receive(self: &Arc<Self>, seq: u32, data: &[u8], rt: &tokio::runtime::Handle) {
        let mut pcm = Vec::with_capacity(FRAME * CHANNELS * 2);
        let pending;
        {
            let mut d = self.decoder.lock().unwrap();
            if d.is_none() {
                *d = Decoder::new();
            }
            let ok = d.as_mut().is_some_and(|d| d.decode(seq, data, &mut pcm));
            pending = d.as_ref().is_some_and(|d| d.has_pending());
            if !ok {
                return;
            }
        }
        self.packets.fetch_add(1, Ordering::Relaxed);
        if !pcm.is_empty() {
            self.buffer.lock().unwrap().push(&pcm);
        }
        // A packet that went missing is concealed once it's clearly late.
        if pending && !self.flush_armed.swap(true, Ordering::AcqRel) {
            let me = Arc::clone(self);
            rt.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                me.flush_armed.store(false, Ordering::Release);
                let mut pcm = Vec::with_capacity(FRAME * CHANNELS * 2);
                if let Some(d) = me.decoder.lock().unwrap().as_mut() {
                    d.flush_overdue(&mut pcm);
                }
                if !pcm.is_empty() {
                    me.buffer.lock().unwrap().push(&pcm);
                }
            });
        }
    }

    pub fn stats(&self) -> AudioStats {
        let b = self.buffer.lock().unwrap();
        AudioStats {
            packets: self.packets.load(Ordering::Relaxed),
            played_ms: b.played_frames * 1000 / SAMPLE_RATE as u64,
            underruns: b.underruns,
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
