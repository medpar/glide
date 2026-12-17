//! The GPU's H.264 encoder through GStreamer and VA-API, loaded at run time:
//! constant bitrate, no B-frames, keyframes on request, the bitrate changed
//! live, Annex B with the parameter sets before every keyframe. A machine
//! without GStreamer, its VA plugin or a GPU that encodes H.264 gets None,
//! and OpenH264 runs instead.
//!
//! `GLIDE_GST_ENCODER` names another encoder element (x264enc, say), so the
//! path can be tested on a machine without a GPU.

use super::encode::{Picture, has_idr};
use super::pw::{open_library, symbol};
use anyhow::{Result, anyhow, bail, ensure};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::{debug, info, warn};

type Ptr = *mut c_void;

struct Lib {
    init_check: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char, *mut Ptr) -> c_int,
    parse_launch: unsafe extern "C" fn(*const c_char, *mut Ptr) -> Ptr,
    bin_get_by_name: unsafe extern "C" fn(Ptr, *const c_char) -> Ptr,
    element_set_state: unsafe extern "C" fn(Ptr, c_int) -> c_int,
    element_get_static_pad: unsafe extern "C" fn(Ptr, *const c_char) -> Ptr,
    pad_send_event: unsafe extern "C" fn(Ptr, Ptr) -> c_int,
    element_factory_find: unsafe extern "C" fn(*const c_char) -> Ptr,
    object_unref: unsafe extern "C" fn(Ptr),
    set_object_arg: unsafe extern "C" fn(Ptr, *const c_char, *const c_char),
    buffer_new_allocate: unsafe extern "C" fn(Ptr, usize, Ptr) -> Ptr,
    buffer_fill: unsafe extern "C" fn(Ptr, usize, *const c_void, usize) -> usize,
    buffer_map: unsafe extern "C" fn(Ptr, *mut MapInfo, c_int) -> c_int,
    buffer_unmap: unsafe extern "C" fn(Ptr, *mut MapInfo),
    sample_get_buffer: unsafe extern "C" fn(Ptr) -> Ptr,
    mini_object_unref: unsafe extern "C" fn(Ptr),
    structure_from_string: unsafe extern "C" fn(*const c_char, *mut *mut c_char) -> Ptr,
    event_new_custom: unsafe extern "C" fn(c_int, Ptr) -> Ptr,
    error_free: unsafe extern "C" fn(Ptr),
    app_src_push_buffer: unsafe extern "C" fn(Ptr, Ptr) -> c_int,
    app_sink_try_pull_sample: unsafe extern "C" fn(Ptr, u64) -> Ptr,
}

/// `GstMapInfo`: the data pointer and size follow the memory and flags.
#[repr(C)]
struct MapInfo {
    memory: Ptr,
    flags: c_int,
    data: *mut u8,
    size: usize,
    maxsize: usize,
    user_data: [Ptr; 4],
    reserved: [Ptr; 4],
}

const STATE_NULL: c_int = 1;
const STATE_PLAYING: c_int = 4;
const STATE_CHANGE_FAILURE: c_int = 0;
const MAP_READ: c_int = 1;
/// `GST_EVENT_CUSTOM_UPSTREAM`: number 256, upstream. Sent into the
/// encoder's source pad, as if from downstream, a key unit request applies
/// to the very next picture; one pushed down from appsrc waits behind the
/// picture already on its way, and the viewer gets a frame it can't decode
/// first.
const EVENT_CUSTOM_UPSTREAM: c_int = (256 << 8) | 1;

fn lib() -> Result<&'static Lib> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| load().map_err(|e| format!("{e:#}"))).as_ref().map_err(|e| anyhow!("GStreamer: {e}"))
}

fn load() -> Result<Lib> {
    let g = open_library(&["libgstreamer-1.0.so.0"])?;
    let app = open_library(&["libgstapp-1.0.so.0"])?;
    let glib = open_library(&["libglib-2.0.so.0"])?;
    let lib = unsafe {
        Lib {
            init_check: symbol(g, "gst_init_check")?,
            parse_launch: symbol(g, "gst_parse_launch")?,
            bin_get_by_name: symbol(g, "gst_bin_get_by_name")?,
            element_set_state: symbol(g, "gst_element_set_state")?,
            element_get_static_pad: symbol(g, "gst_element_get_static_pad")?,
            pad_send_event: symbol(g, "gst_pad_send_event")?,
            element_factory_find: symbol(g, "gst_element_factory_find")?,
            object_unref: symbol(g, "gst_object_unref")?,
            set_object_arg: symbol(g, "gst_util_set_object_arg")?,
            buffer_new_allocate: symbol(g, "gst_buffer_new_allocate")?,
            buffer_fill: symbol(g, "gst_buffer_fill")?,
            buffer_map: symbol(g, "gst_buffer_map")?,
            buffer_unmap: symbol(g, "gst_buffer_unmap")?,
            sample_get_buffer: symbol(g, "gst_sample_get_buffer")?,
            mini_object_unref: symbol(g, "gst_mini_object_unref")?,
            structure_from_string: symbol(g, "gst_structure_new_from_string")?,
            event_new_custom: symbol(g, "gst_event_new_custom")?,
            error_free: symbol(glib, "g_error_free")?,
            app_src_push_buffer: symbol(app, "gst_app_src_push_buffer")?,
            app_sink_try_pull_sample: symbol(app, "gst_app_sink_try_pull_sample")?,
        }
    };
    let mut err: Ptr = null_mut();
    if unsafe { (lib.init_check)(null_mut(), null_mut(), &mut err) } == 0 {
        bail!("{}", unsafe { take_error(&lib, err) });
    }
    Ok(lib)
}

/// The message of a `GError` (domain, code, then the message), freed.
unsafe fn take_error(lib: &Lib, err: Ptr) -> String {
    if err.is_null() {
        return "unknown error".into();
    }
    unsafe {
        let msg = *((err as *const u8).add(8) as *const *const c_char);
        let text = if msg.is_null() { String::new() } else { CStr::from_ptr(msg).to_string_lossy().into_owned() };
        (lib.error_free)(err);
        text
    }
}

fn has_element(lib: &Lib, name: &str) -> bool {
    let Ok(c) = CString::new(name) else { return false };
    let f = unsafe { (lib.element_factory_find)(c.as_ptr()) };
    if f.is_null() {
        return false;
    }
    unsafe { (lib.object_unref)(f) };
    true
}

pub struct Encoder {
    lib: &'static Lib,
    pipeline: Ptr,
    src: Ptr,
    sink: Ptr,
    enc: Ptr,
    /// The encoder's source pad, where key unit requests go in.
    enc_src: Ptr,
    element: String,
    kbps: u32,
    w: usize,
    h: usize,
    fps: u32,
    /// Pictures that came out, for the first few lines of the log.
    out: u32,
    /// The element ignores keyframe requests (x264enc does): a new
    /// pipeline, whose first picture is always one, stands in for them.
    restart_for_key: bool,
}

// SAFETY: GStreamer objects are thread-safe; one thread drives the encoder.
unsafe impl Send for Encoder {}

impl Encoder {
    /// The GPU's encoder for `w`×`h` pictures; None when there isn't one.
    pub fn new(w: usize, h: usize, kbps: u32, fps: u32) -> Result<Option<Encoder>> {
        let forced = std::env::var("GLIDE_GST_ENCODER").ok().filter(|s| !s.is_empty());
        if forced.is_none() && std::path::Path::new("/dev/dri").read_dir().map_or(true, |mut d| d.next().is_none()) {
            return Ok(None);
        }
        let lib = match lib() {
            Ok(l) => l,
            Err(e) if forced.is_some() => return Err(e),
            Err(e) => {
                debug!("{e:#}");
                return Ok(None);
            }
        };
        let candidates: Vec<String> = match &forced {
            Some(f) => vec![f.clone()],
            None => ["vah264enc", "vah264lpenc", "vaapih264enc"].iter().map(|s| s.to_string()).filter(|n| has_element(lib, n)).collect(),
        };
        let mut last = None;
        for element in candidates {
            match Encoder::open(lib, &element, w, h, kbps, fps) {
                Ok(e) => {
                    info!("hardware encoder: {element} through GStreamer");
                    return Ok(Some(e));
                }
                Err(e) => last = Some(e.context(element)),
            }
        }
        match last {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    fn open(lib: &'static Lib, element: &str, w: usize, h: usize, kbps: u32, fps: u32) -> Result<Encoder> {
        let mut e = Encoder::start(lib, element, w, h, kbps, fps)?;
        // The proof: a keyframe comes out of a black picture.
        match e.push_pull(&Picture::new(w, h), false, Duration::from_secs(3))? {
            (_, true) => Ok(e),
            _ => bail!("the first picture isn't a keyframe"),
        }
    }

    /// A pipeline for `element`, playing, nothing pushed yet.
    fn start(lib: &'static Lib, element: &str, w: usize, h: usize, kbps: u32, fps: u32) -> Result<Encoder> {
        let settings = match element {
            "vah264enc" | "vah264lpenc" => format!("rate-control=cbr bitrate={kbps} b-frames=0 ref-frames=1 target-usage=7"),
            "vaapih264enc" => format!("rate-control=cbr bitrate={kbps} max-bframes=0"),
            "x264enc" => format!("tune=zerolatency speed-preset=ultrafast bitrate={kbps} bframes=0 pass=cbr"),
            _ => format!("bitrate={kbps}"),
        };
        // The VA elements take NV12 in GPU memory; vapostproc converts there.
        let convert = if element.starts_with("va") && has_element(lib, "vapostproc") { "vapostproc" } else { "videoconvert ! video/x-raw,format=NV12" };
        let desc = format!(
            "appsrc name=src is-live=true do-timestamp=true format=time block=false \
             caps=video/x-raw,format=I420,width={w},height={h},framerate={fps}/1 ! {convert} ! \
             {element} name=enc {settings} ! h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=sink sync=false max-buffers=4"
        );
        let c = CString::new(desc)?;
        let mut err: Ptr = null_mut();
        let pipeline = unsafe { (lib.parse_launch)(c.as_ptr(), &mut err) };
        if !err.is_null() {
            let msg = unsafe { take_error(lib, err) };
            if !pipeline.is_null() {
                unsafe { (lib.object_unref)(pipeline) };
            }
            bail!("{msg}");
        }
        if pipeline.is_null() {
            bail!("no pipeline");
        }
        let get = |name: &str| {
            let n = CString::new(name).unwrap();
            unsafe { (lib.bin_get_by_name)(pipeline, n.as_ptr()) }
        };
        let (src, sink, enc) = (get("src"), get("sink"), get("enc"));
        let enc_src = if enc.is_null() { null_mut() } else { unsafe { (lib.element_get_static_pad)(enc, c"src".as_ptr()) } };
        let e = Encoder { lib, pipeline, src, sink, enc, enc_src, element: element.to_string(), kbps, w, h, fps, out: 0, restart_for_key: false };
        if src.is_null() || sink.is_null() || enc.is_null() || enc_src.is_null() {
            bail!("pipeline without its elements");
        }
        // A live pipeline finishes starting with its first picture, so
        // that goes in at once rather than after waiting for the state.
        if unsafe { (lib.element_set_state)(pipeline, STATE_PLAYING) } == STATE_CHANGE_FAILURE {
            bail!("the pipeline doesn't start");
        }
        Ok(e)
    }

    /// Swaps in a new pipeline; its first picture is a keyframe.
    fn restart(&mut self) -> Result<()> {
        let mut fresh = Encoder::start(self.lib, &self.element, self.w, self.h, self.kbps, self.fps)?;
        fresh.out = self.out;
        fresh.restart_for_key = self.restart_for_key;
        // The old pipeline stops as it drops.
        drop(std::mem::replace(self, fresh));
        Ok(())
    }

    pub fn name(&self) -> String {
        format!("{} (GStreamer)", self.element)
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        if kbps == self.kbps {
            return;
        }
        self.kbps = kbps;
        let (name, value) = (CString::new("bitrate").unwrap(), CString::new(kbps.to_string()).unwrap());
        unsafe { (self.lib.set_object_arg)(self.enc, name.as_ptr(), value.as_ptr()) };
    }

    pub fn encode(&mut self, p: &Picture, key: bool) -> Result<Option<(Vec<u8>, bool)>> {
        let t = std::time::Instant::now();
        let (mut data, mut k) = if key && self.restart_for_key {
            self.restart()?;
            self.push_pull(p, false, Duration::from_secs(3))?
        } else {
            self.push_pull(p, key, Duration::from_millis(250))?
        };
        if key && !k {
            // The request was ignored, and the viewer can't show what came
            // out: the same picture again, from a new pipeline.
            warn!("{} ignores keyframe requests; a new pipeline makes each one", self.element);
            self.restart_for_key = true;
            self.restart()?;
            (data, k) = self.push_pull(p, false, Duration::from_secs(3))?;
            ensure!(k, "a new pipeline didn't start with a keyframe");
        }
        self.out += 1;
        if self.out <= 3 {
            info!("{}: picture {} is {} bytes{} after {} ms", self.element, self.out, data.len(), if k { ", a keyframe" } else { "" }, t.elapsed().as_millis());
        }
        Ok(Some((data, k)))
    }

    /// One picture in, its H.264 out; never empty.
    fn push_pull(&mut self, p: &Picture, key: bool, wait: Duration) -> Result<(Vec<u8>, bool)> {
        let lib = self.lib;
        if key {
            let s = CString::new("GstForceKeyUnit, all-headers=(boolean)true").unwrap();
            unsafe {
                let st = (lib.structure_from_string)(s.as_ptr(), null_mut());
                if !st.is_null() {
                    let ev = (lib.event_new_custom)(EVENT_CUSTOM_UPSTREAM, st);
                    // Takes the event.
                    if !ev.is_null() && (lib.pad_send_event)(self.enc_src, ev) == 0 {
                        debug!("{}: the key unit request wasn't taken", self.element);
                    }
                }
            }
        }
        let size = p.y.len() + p.u.len() + p.v.len();
        unsafe {
            let buf = (lib.buffer_new_allocate)(null_mut(), size, null_mut());
            if buf.is_null() {
                bail!("out of memory");
            }
            (lib.buffer_fill)(buf, 0, p.y.as_ptr() as *const c_void, p.y.len());
            (lib.buffer_fill)(buf, p.y.len(), p.u.as_ptr() as *const c_void, p.u.len());
            (lib.buffer_fill)(buf, p.y.len() + p.u.len(), p.v.as_ptr() as *const c_void, p.v.len());
            // Takes the buffer.
            let r = (lib.app_src_push_buffer)(self.src, buf);
            if r != 0 {
                bail!("the encoder refused a picture ({r})");
            }
            let sample = (lib.app_sink_try_pull_sample)(self.sink, wait.as_nanos() as u64);
            if sample.is_null() {
                bail!("the encoder gave nothing back");
            }
            let out = (lib.sample_get_buffer)(sample);
            let mut info: MapInfo = std::mem::zeroed();
            let data = if !out.is_null() && (lib.buffer_map)(out, &mut info, MAP_READ) != 0 {
                let v = std::slice::from_raw_parts(info.data, info.size).to_vec();
                (lib.buffer_unmap)(out, &mut info);
                v
            } else {
                Vec::new()
            };
            (lib.mini_object_unref)(sample);
            if data.is_empty() {
                bail!("the encoder gave back an empty picture");
            }
            let k = has_idr(&data);
            Ok((data, k))
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            (self.lib.element_set_state)(self.pipeline, STATE_NULL);
            for p in [self.enc_src, self.src, self.sink, self.enc] {
                if !p.is_null() {
                    (self.lib.object_unref)(p);
                }
            }
            (self.lib.object_unref)(self.pipeline);
        }
    }
}
