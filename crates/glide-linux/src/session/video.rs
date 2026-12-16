//! Decoding the PC's picture, newest frame first.
//!
//! Backends, fastest first:
//! - **VA-API, zero copy**: `vah264dec`/`vah265dec` decode on the GPU and
//!   `vapostproc` turns the frame into RGB in a DMA-BUF that GTK shows as a
//!   `GdkDmabufTexture` (inside a `GtkGraphicsOffload`, so GNOME 46 can scan
//!   it out directly). Converting to RGB on the GPU keeps the colours right:
//!   GTK 4.14 has no way to say a YUV DMA-BUF is BT.709 or full range.
//! - **VA-API, copy**: the same, read back into memory, when GTK can't
//!   import the DMA-BUF.
//! - **GStreamer software**: `avdec_h264` (or `openh264dec`) and `videoconvert`.
//! - **Built-in**: OpenH264 compiled into Glide, so a picture always shows.
//!
//! Frames are never queued for display: each decoded frame replaces the
//! one before it if that wasn't shown yet, and nothing waits on a clock.
//! When the decoder falls behind, frames are skipped until the next
//! keyframe, which is asked for at once.

use bytes::Bytes;
use glide_core::{Codec, VideoHeader, video_flags};
use gst::prelude::*;
use gtk::gdk;
use gtk::prelude::*;
use gtk::glib;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Va,
    VaCopy,
    Gst,
    Builtin,
}

impl Backend {
    pub fn title(self) -> &'static str {
        match self {
            Backend::Va => "VA-API (DMA-BUF)",
            Backend::VaCopy => "VA-API",
            Backend::Gst => "GStreamer software",
            Backend::Builtin => "OpenH264 software",
        }
    }
}

/// What this computer can decode, found once at startup.
#[derive(Clone, Debug, Default)]
pub struct Caps {
    /// Usable backends, best first.
    pub backends: Vec<Backend>,
    /// HEVC Main and Main10 in hardware.
    pub hevc: bool,
    /// RGB DMA-BUF formats GTK can import, as GStreamer's `drm-format` strings.
    pub dmabuf_formats: Vec<String>,
    gst_software: Option<&'static str>,
}

/// "No explicit modifier" (drm_fourcc.h).
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const DRM_XR24: u32 = u32::from_le_bytes(*b"XR24");
const DRM_AR24: u32 = u32::from_le_bytes(*b"AR24");
const DRM_XB24: u32 = u32::from_le_bytes(*b"XB24");
const DRM_AB24: u32 = u32::from_le_bytes(*b"AB24");

fn has(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

/// Whether the sink of `factory` lists `profile` (e.g. HEVC "main-10").
fn supports_profile(factory: &str, profile: &str) -> bool {
    let Some(f) = gst::ElementFactory::find(factory) else { return false };
    f.static_pad_templates().iter().filter(|t| t.direction() == gst::PadDirection::Sink).any(|t| {
        let caps = t.caps();
        caps.iter().any(|s| match s.value("profile") {
            Ok(v) => {
                if let Ok(p) = v.get::<&str>() {
                    p == profile
                } else if let Ok(list) = v.get::<gst::List>() {
                    list.iter().any(|p| p.get::<&str>().is_ok_and(|p| p == profile))
                } else {
                    false
                }
            }
            // No profile field: anything goes.
            Err(_) => true,
        })
    })
}

impl Caps {
    /// Must run on the main thread, after `gst::init`.
    pub fn probe(display: &gdk::Display, gst_ok: bool) -> Caps {
        let mut caps = Caps::default();
        let force = std::env::var("GLIDE_DECODER").unwrap_or_default();
        if gst_ok {
            let va = has("vah264dec") && has("vapostproc") && has("h264parse");
            let formats = display.dmabuf_formats();
            for i in 0..formats.n_formats() {
                let (fourcc, modifier) = formats.format(i);
                // GStreamer names only explicit modifiers (not DRM_FORMAT_MOD_INVALID).
                if [DRM_XR24, DRM_AR24, DRM_XB24, DRM_AB24].contains(&fourcc) && modifier != DRM_FORMAT_MOD_INVALID {
                    let name = gst_video::dma_drm_fourcc_to_string(fourcc, modifier).to_string();
                    if !caps.dmabuf_formats.contains(&name) {
                        caps.dmabuf_formats.push(name);
                    }
                }
            }
            if va && !caps.dmabuf_formats.is_empty() {
                caps.backends.push(Backend::Va);
            }
            if va {
                caps.backends.push(Backend::VaCopy);
            }
            caps.gst_software = ["avdec_h264", "openh264dec"].into_iter().find(|d| has(d));
            if caps.gst_software.is_some() && has("h264parse") && has("videoconvert") {
                caps.backends.push(Backend::Gst);
            }
            caps.hevc = va && has("h265parse") && has("vah265dec") && supports_profile("vah265dec", "main-10");
        }
        if cfg!(feature = "openh264") {
            caps.backends.push(Backend::Builtin);
        }
        let only = match force.as_str() {
            "va" => Some(Backend::Va),
            "va-copy" => Some(Backend::VaCopy),
            "gst" => Some(Backend::Gst),
            "openh264" | "builtin" => Some(Backend::Builtin),
            _ => None,
        };
        if let Some(b) = only {
            caps.backends.retain(|x| *x == b);
            if !matches!(b, Backend::Va | Backend::VaCopy) {
                caps.hevc = false;
            }
        }
        caps
    }

    pub fn describe(&self) -> String {
        let names: Vec<&str> = self.backends.iter().map(|b| b.title()).collect();
        format!("decoders: {}; HEVC: {}", if names.is_empty() { "none".into() } else { names.join(", ") }, self.hevc)
    }
}

/// A decoded frame waiting for the screen.
pub enum Picture {
    /// A GStreamer sample: an RGB DMA-BUF (`dmabuf`) or BGRx in memory.
    Sample { sample: gst::Sample, dmabuf: bool },
    /// BGRx from the built-in decoder.
    #[cfg_attr(not(feature = "openh264"), allow(dead_code))]
    Bgrx { data: glib::Bytes, width: u32, height: u32, stride: u32 },
}

pub struct Frame {
    pub picture: Picture,
    /// When the encoded frame arrived and when it was decoded (glib monotonic µs).
    pub received_us: i64,
    pub decoded_us: i64,
    /// Capture on the PC to arrival here, or -1.
    pub network_us: i64,
}

/// Timings for the connection information and test runs.
#[derive(Default, Clone, Debug)]
pub struct Timings {
    pub decoded: u64,
    pub skipped: u64,
    pub superseded: u64,
    pub decode_us: Vec<u32>,
    pub fallbacks: Vec<String>,
}

struct Pending {
    pts: u64,
    received_us: i64,
    network_us: i64,
}

struct Shared {
    slot: Mutex<Option<Frame>>,
    wake: async_channel::Sender<()>,
    pending: Mutex<VecDeque<Pending>>,
    timings: Mutex<Timings>,
    failed: AtomicBool,
}

impl Shared {
    fn deliver(&self, picture: Picture, pts: u64) {
        let now = glib::monotonic_time();
        let mut info = None;
        {
            let mut p = self.pending.lock().unwrap();
            while let Some(front) = p.front() {
                if front.pts > pts {
                    break;
                }
                let f = p.pop_front().unwrap();
                if f.pts == pts {
                    info = Some(f);
                }
            }
        }
        let (received_us, network_us) = info.map(|i| (i.received_us, i.network_us)).unwrap_or((now, -1));
        {
            let mut t = self.timings.lock().unwrap();
            t.decoded += 1;
            if t.decode_us.len() < 100_000 {
                t.decode_us.push((now - received_us).clamp(0, u32::MAX as i64) as u32);
            }
        }
        let old = self.slot.lock().unwrap().replace(Frame { picture, received_us, decoded_us: now, network_us });
        if old.is_some() {
            self.timings.lock().unwrap().superseded += 1;
        }
        let _ = self.wake.try_send(());
    }
}

enum Engine {
    None,
    Gst(GstEngine),
    #[cfg(feature = "openh264")]
    Builtin(BuiltinEngine),
}

/// The decoder of one session. `push` runs on the network thread.
pub struct Video {
    caps: Caps,
    shared: Arc<Shared>,
    state: Mutex<State>,
    request_keyframe: Box<dyn Fn() + Send + Sync>,
    epoch: i64,
    frames_in: AtomicU64,
}

struct State {
    engine: Engine,
    /// Index into `caps.backends`.
    backend: usize,
    format: Option<(Codec, bool, bool)>,
    waiting_for_key: bool,
    /// When a keyframe was last asked for (glib monotonic µs).
    asked_key_us: i64,
}

impl Video {
    pub fn new(caps: Caps, request_keyframe: Box<dyn Fn() + Send + Sync>) -> (Arc<Video>, async_channel::Receiver<()>) {
        let (wake, rx) = async_channel::bounded(1);
        let shared = Arc::new(Shared {
            slot: Mutex::new(None),
            wake,
            pending: Mutex::new(VecDeque::new()),
            timings: Mutex::new(Timings::default()),
            failed: AtomicBool::new(false),
        });
        let v = Video {
            caps,
            shared,
            state: Mutex::new(State { engine: Engine::None, backend: 0, format: None, waiting_for_key: true, asked_key_us: 0 }),
            request_keyframe,
            epoch: glib::monotonic_time(),
            frames_in: AtomicU64::new(0),
        };
        (Arc::new(v), rx)
    }

    pub fn backend(&self) -> Option<Backend> {
        let st = self.state.lock().unwrap();
        self.caps.backends.get(st.backend).copied()
    }

    /// The newest decoded frame, if one came since the last call.
    pub fn take(&self) -> Option<Frame> {
        self.shared.slot.lock().unwrap().take()
    }

    pub fn timings(&self) -> Timings {
        self.shared.timings.lock().unwrap().clone()
    }

    /// The frame shown can't be displayed this way: try the next backend.
    pub fn picture_failed(&self, why: &str) {
        eprintln!("glide: video: {why}; trying the next decoder");
        self.shared.failed.store(true, Ordering::Release);
        (self.request_keyframe)();
    }

    /// Forget the stream (a new connection starts with a keyframe).
    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.engine = Engine::None;
        st.format = None;
        st.waiting_for_key = true;
        self.shared.pending.lock().unwrap().clear();
        self.shared.slot.lock().unwrap().take();
    }

    pub fn push(&self, header: &VideoHeader, data: Bytes, network_us: i64) {
        let key = header.is_keyframe();
        let format = (header.codec, header.flags & video_flags::FULL_RANGE != 0, header.flags & video_flags::TEN_BIT != 0);
        let mut st = self.state.lock().unwrap();
        if self.shared.failed.swap(false, Ordering::AcqRel) {
            let failed = self.caps.backends.get(st.backend).copied();
            st.engine = Engine::None;
            st.backend += 1;
            st.waiting_for_key = true;
            self.shared.timings.lock().unwrap().fallbacks.push(format!("{failed:?}"));
        }
        if st.format != Some(format) {
            st.engine = Engine::None;
            st.format = Some(format);
            st.waiting_for_key = true;
        }
        let now = glib::monotonic_time();
        if st.waiting_for_key && !key {
            self.shared.timings.lock().unwrap().skipped += 1;
            // Ask (again) now and then: after a decoder change none may be on its way.
            if now - st.asked_key_us > 500_000 {
                st.asked_key_us = now;
                drop(st);
                (self.request_keyframe)();
            }
            return;
        }
        // Behind: frames still in the decoder after 100 ms, or more than 3 of them.
        if !key {
            let p = self.shared.pending.lock().unwrap();
            let behind = p.len() > 3 || p.front().is_some_and(|f| now - f.received_us > 100_000);
            drop(p);
            if behind {
                st.waiting_for_key = true;
                st.asked_key_us = now;
                self.shared.timings.lock().unwrap().skipped += 1;
                drop(st);
                (self.request_keyframe)();
                return;
            }
        }
        st.waiting_for_key = false;
        if matches!(st.engine, Engine::None) {
            loop {
                let Some(backend) = self.caps.backends.get(st.backend).copied() else {
                    eprintln!("glide: video: no decoder can show this stream ({:?})", header.codec);
                    return;
                };
                match self.start(backend, format) {
                    Ok(e) => {
                        eprintln!("glide: video: {} for {:?}{}", backend.title(), header.codec, if format.2 { " 10-bit" } else { "" });
                        st.engine = e;
                        break;
                    }
                    Err(e) => {
                        eprintln!("glide: video: {} can't start: {e:#}", backend.title());
                        self.shared.timings.lock().unwrap().fallbacks.push(format!("{backend:?}"));
                        st.backend += 1;
                    }
                }
            }
            self.shared.pending.lock().unwrap().clear();
        }
        let pts = (now - self.epoch).max(0) as u64 * 1000 + self.frames_in.fetch_add(1, Ordering::Relaxed) % 1000;
        self.shared.pending.lock().unwrap().push_back(Pending { pts, received_us: now, network_us });
        let ok = match &st.engine {
            Engine::None => false,
            Engine::Gst(g) => g.push(data, pts),
            #[cfg(feature = "openh264")]
            Engine::Builtin(b) => b.push(data, pts, format.1),
        };
        if !ok {
            self.shared.failed.store(true, Ordering::Release);
        }
    }

    fn start(&self, backend: Backend, (codec, full_range, _ten_bit): (Codec, bool, bool)) -> anyhow::Result<Engine> {
        match backend {
            Backend::Builtin => {
                if codec != Codec::H264 {
                    anyhow::bail!("only H.264");
                }
                #[cfg(feature = "openh264")]
                return Ok(Engine::Builtin(BuiltinEngine::start(self.shared.clone())?));
                #[cfg(not(feature = "openh264"))]
                anyhow::bail!("not built in");
            }
            _ => Ok(Engine::Gst(GstEngine::start(backend, codec, full_range, &self.caps, self.shared.clone())?)),
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.engine = Engine::None;
        }
    }
}

// MARK: - GStreamer

struct GstEngine {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
}

impl GstEngine {
    fn start(backend: Backend, codec: Codec, full_range: bool, caps: &Caps, shared: Arc<Shared>) -> anyhow::Result<GstEngine> {
        let hevc = codec == Codec::Hevc;
        let colorimetry = if full_range { "1:3:5:1" } else { "bt709" };
        let in_caps: gst::Caps = format!(
            "{},stream-format=byte-stream,alignment=au,colorimetry={colorimetry}",
            if hevc { "video/x-h265" } else { "video/x-h264" }
        )
        .parse()?;
        let src = gst_app::AppSrc::builder()
            .name("src")
            .caps(&in_caps)
            .is_live(true)
            .format(gst::Format::Time)
            .do_timestamp(false)
            .block(false)
            .build();
        let parse = gst::ElementFactory::make(if hevc { "h265parse" } else { "h264parse" }).build()?;
        let (decoder, post, out_caps, dmabuf) = match backend {
            Backend::Va | Backend::VaCopy => {
                let dec = gst::ElementFactory::make(if hevc { "vah265dec" } else { "vah264dec" }).build()?;
                let post = gst::ElementFactory::make("vapostproc").build()?;
                if backend == Backend::Va {
                    let list = caps.dmabuf_formats.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(",");
                    let c: gst::Caps = format!("video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format={{{list}}}").parse()?;
                    (dec, post, c, true)
                } else {
                    (dec, post, "video/x-raw,format=BGRx".parse::<gst::Caps>()?, false)
                }
            }
            Backend::Gst => {
                if hevc {
                    anyhow::bail!("HEVC needs VA-API");
                }
                let name = caps.gst_software.ok_or_else(|| anyhow::anyhow!("no software decoder"))?;
                let dec = gst::ElementFactory::make(name).build()?;
                if dec.find_property("thread-type").is_some() {
                    // Frame threads hold frames back; slices don't.
                    dec.set_property_from_str("thread-type", "slice");
                }
                let conv = gst::ElementFactory::make("videoconvert").build()?;
                if conv.find_property("n-threads").is_some() {
                    let n = std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(2) as u32;
                    conv.set_property("n-threads", n);
                }
                (dec, conv, "video/x-raw,format=BGRx".parse::<gst::Caps>()?, false)
            }
            Backend::Builtin => anyhow::bail!("not a GStreamer backend"),
        };
        if decoder.find_property("compliance").is_some() {
            // Output each picture as soon as it's decoded (no B-frames here).
            decoder.set_property_from_str("compliance", "flexible");
        }
        let sink = gst_app::AppSink::builder()
            .name("sink")
            .caps(&out_caps)
            .sync(false)
            .max_buffers(1)
            .drop(true)
            .enable_last_sample(false)
            .build();
        let s2 = shared.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let pts = sample.buffer().and_then(|b| b.pts()).map(|t| t.nseconds()).unwrap_or(0);
                    s2.deliver(Picture::Sample { sample, dmabuf }, pts);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([src.upcast_ref::<gst::Element>(), &parse, &decoder, &post, sink.upcast_ref()])?;
        gst::Element::link_many([src.upcast_ref::<gst::Element>(), &parse, &decoder, &post, sink.upcast_ref()])?;
        // Nothing here waits on a clock.
        pipeline.use_clock(None::<&gst::Clock>);
        let s3 = shared.clone();
        if let Some(bus) = pipeline.bus() {
            bus.set_sync_handler(move |_, msg| {
                if let gst::MessageView::Error(e) = msg.view() {
                    eprintln!("glide: video: {}: {}", e.src().map(|s| s.name().to_string()).unwrap_or_default(), e.error());
                    s3.failed.store(true, Ordering::Release);
                }
                gst::BusSyncReply::Drop
            });
        }
        pipeline.set_state(gst::State::Playing)?;
        Ok(GstEngine { pipeline, src })
    }

    fn push(&self, data: Bytes, pts: u64) -> bool {
        let mut buf = gst::Buffer::from_slice(data);
        if let Some(b) = buf.get_mut() {
            b.set_pts(gst::ClockTime::from_nseconds(pts));
            b.set_dts(gst::ClockTime::from_nseconds(pts));
        }
        self.src.push_buffer(buf).is_ok()
    }
}

impl Drop for GstEngine {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

// MARK: - Built-in OpenH264

#[cfg(feature = "openh264")]
struct BuiltinEngine {
    tx: std::sync::mpsc::SyncSender<(Bytes, u64, bool)>,
}

/// Recycles BGRx buffers: a frame's memory comes back when GTK lets go of its texture.
#[cfg(feature = "openh264")]
struct Pooled {
    data: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

#[cfg(feature = "openh264")]
impl AsRef<[u8]> for Pooled {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

#[cfg(feature = "openh264")]
impl Drop for Pooled {
    fn drop(&mut self) {
        let mut pool = self.pool.lock().unwrap();
        if pool.len() < 4 {
            pool.push(std::mem::take(&mut self.data));
        }
    }
}

#[cfg(feature = "openh264")]
impl BuiltinEngine {
    fn start(shared: Arc<Shared>) -> anyhow::Result<BuiltinEngine> {
        use openh264::formats::YUVSource;
        let mut decoder = openh264::decoder::Decoder::new()?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Bytes, u64, bool)>(8);
        let pool: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
        std::thread::Builder::new().name("glide-h264".into()).spawn(move || {
            while let Ok((data, pts, full_range)) = rx.recv() {
                match decoder.decode(&data) {
                    Ok(Some(yuv)) => {
                        let (w, h) = yuv.dimensions();
                        let (sy, su, sv) = yuv.strides();
                        let stride = w * 4;
                        let mut out = pool.lock().unwrap().pop().unwrap_or_default();
                        out.resize(stride * h, 0);
                        crate::yuv::i420_to_bgrx(
                            crate::yuv::Planes { y: yuv.y(), u: yuv.u(), v: yuv.v(), y_stride: sy, u_stride: su, v_stride: sv },
                            w,
                            h,
                            full_range,
                            &mut out,
                            stride,
                        );
                        let bytes = glib::Bytes::from_owned(Pooled { data: out, pool: pool.clone() });
                        shared.deliver(Picture::Bgrx { data: bytes, width: w as u32, height: h as u32, stride: stride as u32 }, pts);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("glide: video: OpenH264: {e}");
                        shared.failed.store(true, Ordering::Release);
                    }
                }
            }
        })?;
        Ok(BuiltinEngine { tx })
    }

    fn push(&self, data: Bytes, pts: u64, full_range: bool) -> bool {
        match self.tx.try_send((data, pts, full_range)) {
            Ok(()) => true,
            // Full: the frame is dropped and the decoder catches up from a keyframe.
            Err(std::sync::mpsc::TrySendError::Full(_)) => true,
            Err(_) => false,
        }
    }
}

// MARK: - Turning a frame into a texture (main thread)

/// The texture for a frame, or why it can't be shown.
pub fn texture(display: &gdk::Display, picture: Picture) -> Result<gdk::Texture, String> {
    match picture {
        Picture::Bgrx { data, width, height, stride } => {
            Ok(gdk::MemoryTexture::new(width as i32, height as i32, gdk::MemoryFormat::B8g8r8x8, &data, stride as usize)
                .upcast())
        }
        Picture::Sample { sample, dmabuf: false } => {
            let caps = sample.caps().ok_or("no caps")?;
            let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
            let buffer = sample.buffer_owned().ok_or("no buffer")?;
            let (offset, stride) = match buffer.meta::<gst_video::VideoMeta>() {
                Some(m) => (m.offset()[0], m.stride()[0]),
                None => (info.offset()[0], info.stride()[0]),
            };
            let (w, h) = (info.width() as i32, info.height() as i32);
            let mapped = buffer.into_mapped_buffer_readable().map_err(|_| "can't map the frame")?;
            let bytes = glib::Bytes::from_owned(mapped);
            let bytes = if offset > 0 { glib::Bytes::from_bytes(&bytes, offset..) } else { bytes };
            Ok(gdk::MemoryTexture::new(w, h, gdk::MemoryFormat::B8g8r8x8, &bytes, stride as usize).upcast())
        }
        Picture::Sample { sample, dmabuf: true } => {
            // Plane fds, offsets and strides, read before the sample moves into the texture.
            let (width, height, fourcc, modifier, planes) = {
                let caps = sample.caps().ok_or("no caps")?;
                let info = gst_video::VideoInfoDmaDrm::from_caps(caps).map_err(|e| e.to_string())?;
                let buffer = sample.buffer().ok_or("no buffer")?;
                let meta = buffer.meta::<gst_video::VideoMeta>();
                let n_planes = meta.as_ref().map(|m| m.n_planes()).unwrap_or(1).max(1) as usize;
                let mut planes = Vec::with_capacity(n_planes);
                for plane in 0..n_planes {
                    let (offset, stride) = match &meta {
                        Some(m) => (m.offset()[plane], m.stride()[plane]),
                        None => (info.offset()[plane], info.stride()[plane]),
                    };
                    let (range, skip) = buffer.find_memory(offset..offset + 1).ok_or("plane outside the buffer")?;
                    let mem = buffer.peek_memory(range.start);
                    let dma = mem.downcast_memory_ref::<gst_allocators::DmaBufMemory>().ok_or("not a DMA-BUF")?;
                    planes.push((dma.fd(), (mem.offset() + skip) as u32, stride as u32));
                }
                (info.width(), info.height(), info.fourcc(), info.modifier(), planes)
            };
            let mut builder = gdk::DmabufTextureBuilder::new()
                .set_display(display)
                .set_width(width)
                .set_height(height)
                .set_fourcc(fourcc)
                .set_modifier(modifier)
                .set_premultiplied(true)
                .set_n_planes(planes.len() as u32);
            for (i, (fd, offset, stride)) in planes.into_iter().enumerate() {
                // SAFETY: the sample (and with it the fd) lives until GTK releases the texture.
                builder = unsafe { builder.set_fd(i as u32, fd) };
                builder = builder.set_offset(i as u32, offset).set_stride(i as u32, stride);
            }
            // SAFETY: the release function keeps the sample alive as long as GTK needs it.
            unsafe { builder.build_with_release_func(move || drop(sample)) }.map_err(|e| e.to_string())
        }
    }
}
