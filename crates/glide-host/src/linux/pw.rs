//! PipeWire, loaded at run time (libpipewire-0.3.so.0), so the host starts,
//! and SSH works, on a machine without it. Only what screen and sound capture
//! need: a thread loop, a connection, input streams, and SPA pods built and
//! read by hand. The structures below are PipeWire's stable ABI (1.0).

use anyhow::{Result, anyhow, bail};
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::{Arc, OnceLock};

#[repr(C)]
struct SpaList {
    next: *mut SpaList,
    prev: *mut SpaList,
}

#[repr(C)]
struct SpaCallbacks {
    funcs: *const c_void,
    data: *mut c_void,
}

/// A listener's slot in an object's hook list; PipeWire writes into it until
/// the object is destroyed.
#[repr(C)]
struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: *const c_void,
    private: *mut c_void,
}

#[repr(C)]
struct SpaDictItem {
    key: *const c_char,
    value: *const c_char,
}

#[repr(C)]
struct SpaDict {
    flags: u32,
    n_items: u32,
    items: *const SpaDictItem,
}

#[repr(C)]
pub struct SpaPod {
    pub size: u32,
    pub type_: u32,
}

#[repr(C)]
pub struct PwBuffer {
    pub buffer: *mut SpaBuffer,
}

#[repr(C)]
pub struct SpaBuffer {
    pub n_metas: u32,
    pub n_datas: u32,
    pub metas: *mut SpaMeta,
    pub datas: *mut SpaData,
}

#[repr(C)]
pub struct SpaMeta {
    pub type_: u32,
    pub size: u32,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct SpaData {
    pub type_: u32,
    pub flags: u32,
    pub fd: i64,
    pub mapoffset: u32,
    pub maxsize: u32,
    pub data: *mut c_void,
    pub chunk: *mut SpaChunk,
}

#[repr(C)]
pub struct SpaChunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}

/// `struct spa_meta_region`: a damaged area, or the crop.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MetaRegion {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// `struct spa_meta_cursor`.
#[repr(C)]
pub struct MetaCursor {
    pub id: u32,
    pub flags: u32,
    pub x: i32,
    pub y: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub bitmap_offset: u32,
}

/// `struct spa_meta_bitmap`, the cursor's picture after it.
#[repr(C)]
pub struct MetaBitmap {
    pub format: u32,
    pub w: u32,
    pub h: u32,
    pub stride: i32,
    pub offset: u32,
}

/// `struct pw_stream_events`, version 2.
#[repr(C)]
pub struct StreamEvents {
    pub version: u32,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    pub control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    pub io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    pub param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const SpaPod)>,
    pub add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    pub remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    pub process: Option<unsafe extern "C" fn(*mut c_void)>,
    pub drained: Option<unsafe extern "C" fn(*mut c_void)>,
    pub command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    pub trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

pub const STREAM_EVENTS_VERSION: u32 = 2;

// SPA ids (spa/utils/type.h, spa/param/*.h, spa/buffer/*.h).
pub const T_ID: u32 = 3;
pub const T_INT: u32 = 4;
pub const T_RECT: u32 = 10;
pub const T_FRAC: u32 = 11;
pub const T_ARRAY: u32 = 13;
pub const T_OBJECT: u32 = 15;
pub const T_CHOICE: u32 = 19;
pub const OBJECT_FORMAT: u32 = 0x40003;
pub const OBJECT_PARAM_BUFFERS: u32 = 0x40004;
pub const OBJECT_PARAM_META: u32 = 0x40005;
pub const PARAM_ENUM_FORMAT: u32 = 3;
pub const PARAM_FORMAT: u32 = 4;
pub const PARAM_BUFFERS: u32 = 5;
pub const PARAM_META: u32 = 6;
pub const CHOICE_RANGE: u32 = 1;
#[cfg_attr(not(test), allow(dead_code))]
pub const CHOICE_ENUM: u32 = 3;
pub const CHOICE_FLAGS: u32 = 4;
pub const FORMAT_MEDIA_TYPE: u32 = 1;
pub const FORMAT_MEDIA_SUBTYPE: u32 = 2;
pub const MEDIA_AUDIO: u32 = 1;
pub const MEDIA_VIDEO: u32 = 2;
pub const SUBTYPE_RAW: u32 = 1;
pub const AUDIO_FORMAT: u32 = 0x10001;
pub const AUDIO_RATE: u32 = 0x10003;
pub const AUDIO_CHANNELS: u32 = 0x10004;
pub const AUDIO_POSITION: u32 = 0x10005;
pub const AUDIO_F32_LE: u32 = 0x11b;
pub const CHANNEL_FL: u32 = 3;
pub const CHANNEL_FR: u32 = 4;
pub const VIDEO_FORMAT: u32 = 0x20001;
pub const VIDEO_SIZE: u32 = 0x20003;
pub const VIDEO_FRAMERATE: u32 = 0x20004;
pub const VIDEO_MAX_FRAMERATE: u32 = 0x20005;
pub const VIDEO_BGRX: u32 = 8;
pub const VIDEO_BGRA: u32 = 12;
pub const BUFFERS_DATA_TYPE: u32 = 6;
pub const META_TYPE: u32 = 1;
pub const META_SIZE: u32 = 2;
pub const META_HEADER: u32 = 1;
pub const META_VIDEO_CROP: u32 = 2;
pub const META_VIDEO_DAMAGE: u32 = 3;
pub const META_CURSOR: u32 = 5;
pub const DATA_MEM_PTR: u32 = 1;
pub const DATA_MEM_FD: u32 = 2;
pub const CHUNK_FLAG_CORRUPTED: i32 = 1;
pub const DIRECTION_INPUT: u32 = 0;
pub const STREAM_FLAG_AUTOCONNECT: u32 = 1;
pub const STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
pub const STATE_ERROR: c_int = -1;
pub const STATE_UNCONNECTED: c_int = 0;
pub const ID_ANY: u32 = u32::MAX;

/// Bytes the cursor metadata needs for a picture of `w`×`h` (as Mutter counts).
pub const fn cursor_meta_size(w: u32, h: u32) -> i32 {
    (std::mem::size_of::<MetaCursor>() + std::mem::size_of::<MetaBitmap>()) as i32 + (w * h * 4) as i32
}

struct Lib {
    init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char),
    thread_loop_new: unsafe extern "C" fn(*const c_char, *const SpaDict) -> *mut c_void,
    thread_loop_get_loop: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    thread_loop_start: unsafe extern "C" fn(*mut c_void) -> c_int,
    thread_loop_stop: unsafe extern "C" fn(*mut c_void),
    thread_loop_lock: unsafe extern "C" fn(*mut c_void),
    thread_loop_unlock: unsafe extern "C" fn(*mut c_void),
    thread_loop_destroy: unsafe extern "C" fn(*mut c_void),
    context_new: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    context_destroy: unsafe extern "C" fn(*mut c_void),
    context_connect: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    core_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
    properties_new_dict: unsafe extern "C" fn(*const SpaDict) -> *mut c_void,
    stream_new: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void,
    stream_destroy: unsafe extern "C" fn(*mut c_void),
    stream_add_listener: unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const StreamEvents, *mut c_void),
    stream_connect: unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const SpaPod, u32) -> c_int,
    stream_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream_update_params: unsafe extern "C" fn(*mut c_void, *mut *const SpaPod, u32) -> c_int,
    stream_dequeue_buffer: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
    stream_queue_buffer: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
    get_library_version: unsafe extern "C" fn() -> *const c_char,
}

/// Looks up `name` in the library `handle` as a function pointer.
///
/// # Safety
/// `T` must be the function's real signature.
pub unsafe fn symbol<T: Copy>(handle: *mut c_void, name: &str) -> Result<T> {
    let c = CString::new(name)?;
    let p = unsafe { libc::dlsym(handle, c.as_ptr()) };
    if p.is_null() {
        bail!("{name} is missing");
    }
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

/// Opens the first of `names` that loads.
pub fn open_library(names: &[&str]) -> Result<*mut c_void> {
    for name in names {
        let c = CString::new(*name)?;
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !h.is_null() {
            return Ok(h);
        }
    }
    bail!("{} isn't installed", names[0])
}

impl Lib {
    fn load() -> Result<Lib> {
        let h = open_library(&["libpipewire-0.3.so.0"])?;
        unsafe {
            Ok(Lib {
                init: symbol(h, "pw_init")?,
                thread_loop_new: symbol(h, "pw_thread_loop_new")?,
                thread_loop_get_loop: symbol(h, "pw_thread_loop_get_loop")?,
                thread_loop_start: symbol(h, "pw_thread_loop_start")?,
                thread_loop_stop: symbol(h, "pw_thread_loop_stop")?,
                thread_loop_lock: symbol(h, "pw_thread_loop_lock")?,
                thread_loop_unlock: symbol(h, "pw_thread_loop_unlock")?,
                thread_loop_destroy: symbol(h, "pw_thread_loop_destroy")?,
                context_new: symbol(h, "pw_context_new")?,
                context_destroy: symbol(h, "pw_context_destroy")?,
                context_connect: symbol(h, "pw_context_connect")?,
                core_disconnect: symbol(h, "pw_core_disconnect")?,
                properties_new_dict: symbol(h, "pw_properties_new_dict")?,
                stream_new: symbol(h, "pw_stream_new")?,
                stream_destroy: symbol(h, "pw_stream_destroy")?,
                stream_add_listener: symbol(h, "pw_stream_add_listener")?,
                stream_connect: symbol(h, "pw_stream_connect")?,
                stream_disconnect: symbol(h, "pw_stream_disconnect")?,
                stream_update_params: symbol(h, "pw_stream_update_params")?,
                stream_dequeue_buffer: symbol(h, "pw_stream_dequeue_buffer")?,
                stream_queue_buffer: symbol(h, "pw_stream_queue_buffer")?,
                get_library_version: symbol(h, "pw_get_library_version")?,
            })
        }
    }
}

fn lib() -> Result<&'static Lib> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        let lib = Lib::load().map_err(|e| format!("{e:#}"))?;
        unsafe { (lib.init)(null_mut(), null_mut()) };
        Ok(lib)
    })
    .as_ref()
    .map_err(|e| anyhow!("PipeWire: {e}"))
}

/// The PipeWire library's version, when it loads.
pub fn version() -> Result<String> {
    let lib = lib()?;
    let v = unsafe { (lib.get_library_version)() };
    if v.is_null() {
        return Ok(String::new());
    }
    Ok(unsafe { std::ffi::CStr::from_ptr(v) }.to_string_lossy().into_owned())
}

/// A connection to the user's PipeWire with its own event thread. Stream
/// callbacks run on that thread, with the loop's lock held.
pub struct Loop {
    lib: &'static Lib,
    ptr: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
}

// SAFETY: PipeWire objects are only touched with the loop's lock held (or
// from its own thread, which holds it).
unsafe impl Send for Loop {}
unsafe impl Sync for Loop {}

impl Loop {
    pub fn new(name: &str) -> Result<Arc<Loop>> {
        let lib = lib()?;
        let name = CString::new(name)?;
        unsafe {
            let ptr = (lib.thread_loop_new)(name.as_ptr(), null());
            if ptr.is_null() {
                bail!("PipeWire: can't create a thread loop");
            }
            let context = (lib.context_new)((lib.thread_loop_get_loop)(ptr), null_mut(), 0);
            if context.is_null() {
                (lib.thread_loop_destroy)(ptr);
                bail!("PipeWire: can't create a context");
            }
            if (lib.thread_loop_start)(ptr) < 0 {
                (lib.context_destroy)(context);
                (lib.thread_loop_destroy)(ptr);
                bail!("PipeWire: can't start its thread");
            }
            (lib.thread_loop_lock)(ptr);
            let core = (lib.context_connect)(context, null_mut(), 0);
            (lib.thread_loop_unlock)(ptr);
            if core.is_null() {
                (lib.thread_loop_stop)(ptr);
                (lib.context_destroy)(context);
                (lib.thread_loop_destroy)(ptr);
                bail!("PipeWire isn't running");
            }
            Ok(Arc::new(Loop { lib, ptr, context, core }))
        }
    }

    /// Holds the loop's lock until the guard drops: no callback runs meanwhile.
    pub fn lock(&self) -> LoopGuard<'_> {
        unsafe { (self.lib.thread_loop_lock)(self.ptr) };
        LoopGuard(self)
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        unsafe {
            (self.lib.thread_loop_lock)(self.ptr);
            (self.lib.core_disconnect)(self.core);
            (self.lib.thread_loop_unlock)(self.ptr);
            (self.lib.thread_loop_stop)(self.ptr);
            (self.lib.context_destroy)(self.context);
            (self.lib.thread_loop_destroy)(self.ptr);
        }
    }
}

pub struct LoopGuard<'a>(&'a Loop);

impl Drop for LoopGuard<'_> {
    fn drop(&mut self) {
        unsafe { (self.0.lib.thread_loop_unlock)(self.0.ptr) };
    }
}

/// A stream with its callbacks' data. The data lives until the stream is
/// destroyed; callbacks reach it through the pointer they're given.
pub struct Stream<T: Send + Sync> {
    lp: Arc<Loop>,
    ptr: *mut c_void,
    _hook: Box<SpaHook>,
    data: Box<T>,
}

// SAFETY: see Loop; `T` is shared with the loop's thread, hence Sync.
unsafe impl<T: Send + Sync> Send for Stream<T> {}
unsafe impl<T: Send + Sync> Sync for Stream<T> {}

impl<T: Send + Sync> Stream<T> {
    /// Creates a stream named `name` with `props` (PipeWire keys) whose
    /// callbacks in `events` get a pointer to `data`.
    pub fn new(lp: &Arc<Loop>, name: &str, props: &[(&str, &str)], events: &'static StreamEvents, data: T) -> Result<Stream<T>> {
        let lib = lp.lib;
        let name = CString::new(name)?;
        let owned: Vec<(CString, CString)> =
            props.iter().map(|(k, v)| Ok((CString::new(*k)?, CString::new(*v)?))).collect::<Result<_>>()?;
        let items: Vec<SpaDictItem> = owned.iter().map(|(k, v)| SpaDictItem { key: k.as_ptr(), value: v.as_ptr() }).collect();
        let dict = SpaDict { flags: 0, n_items: items.len() as u32, items: items.as_ptr() };
        let mut hook: Box<SpaHook> = Box::new(unsafe { std::mem::zeroed() });
        let mut data = Box::new(data);
        let _g = lp.lock();
        unsafe {
            let props = (lib.properties_new_dict)(&dict);
            let ptr = (lib.stream_new)(lp.core, name.as_ptr(), props);
            if ptr.is_null() {
                bail!("PipeWire: can't create a stream");
            }
            (lib.stream_add_listener)(ptr, &mut *hook, events, &mut *data as *mut T as *mut c_void);
            Ok(Stream { lp: lp.clone(), ptr, _hook: hook, data })
        }
    }

    pub fn data(&self) -> &T {
        &self.data
    }

    pub fn raw(&self) -> *mut c_void {
        self.ptr
    }

    pub fn lp(&self) -> &Arc<Loop> {
        &self.lp
    }

    /// Connects for capture to node `target` (or any matching node).
    pub fn connect(&self, target: u32, flags: u32, params: &[Pod]) -> Result<()> {
        let mut ptrs: Vec<*const SpaPod> = params.iter().map(Pod::as_ptr).collect();
        let _g = self.lp.lock();
        let r = unsafe { (self.lp.lib.stream_connect)(self.ptr, DIRECTION_INPUT, target, flags, ptrs.as_mut_ptr(), ptrs.len() as u32) };
        if r < 0 {
            bail!("PipeWire: can't connect the stream ({r})");
        }
        Ok(())
    }

    /// Offers new parameters. Call with the loop's lock held (in a callback,
    /// or under `Loop::lock`).
    pub fn update_params_locked(raw: *mut c_void, params: &[Pod]) {
        let Ok(lib) = lib() else { return };
        let mut ptrs: Vec<*const SpaPod> = params.iter().map(Pod::as_ptr).collect();
        unsafe { (lib.stream_update_params)(raw, ptrs.as_mut_ptr(), ptrs.len() as u32) };
    }
}

impl<T: Send + Sync> Drop for Stream<T> {
    fn drop(&mut self) {
        let _g = self.lp.lock();
        unsafe {
            (self.lp.lib.stream_disconnect)(self.ptr);
            (self.lp.lib.stream_destroy)(self.ptr);
        }
    }
}

/// Takes the next filled buffer of `stream` (loop lock held).
pub fn dequeue(stream: *mut c_void) -> *mut PwBuffer {
    match lib() {
        Ok(lib) => unsafe { (lib.stream_dequeue_buffer)(stream) },
        Err(_) => null_mut(),
    }
}

/// Gives a buffer back to `stream` (loop lock held).
pub fn queue(stream: *mut c_void, buffer: *mut PwBuffer) {
    if let Ok(lib) = lib() {
        unsafe { (lib.stream_queue_buffer)(stream, buffer) };
    }
}

/// Finds metadata of `type_` at least `size` bytes long in a buffer.
///
/// # Safety
/// `b` must be a buffer PipeWire handed out and not yet given back.
pub unsafe fn find_meta(b: *const SpaBuffer, type_: u32, size: usize) -> Option<(*mut c_void, usize)> {
    unsafe {
        let b = &*b;
        if b.metas.is_null() {
            return None;
        }
        let metas = std::slice::from_raw_parts(b.metas, b.n_metas as usize);
        metas.iter().find(|m| m.type_ == type_ && m.size as usize >= size && !m.data.is_null()).map(|m| (m.data, m.size as usize))
    }
}

/// A finished SPA pod, 8-byte aligned.
#[derive(Clone)]
pub struct Pod(Vec<u64>);

impl Pod {
    pub fn as_ptr(&self) -> *const SpaPod {
        self.0.as_ptr() as *const SpaPod
    }

    #[cfg(test)]
    pub fn bytes(&self) -> &[u8] {
        let len = 8 + u32::from_ne_bytes(self.0.first().map(|w| w.to_ne_bytes()[..4].try_into().unwrap()).unwrap_or_default()) as usize;
        let all = unsafe { std::slice::from_raw_parts(self.0.as_ptr() as *const u8, self.0.len() * 8) };
        &all[..len.min(all.len())]
    }
}

/// Writes SPA pods: values are a header (size, type) and a body padded to 8 bytes.
pub struct Builder(Vec<u8>);

impl Builder {
    /// An object of `type_` for parameter `id`, its properties written by `f`.
    pub fn object(type_: u32, id: u32, f: impl FnOnce(&mut Builder)) -> Pod {
        let mut b = Builder(Vec::with_capacity(256));
        let at = b.open(T_OBJECT);
        b.w(type_).w(id);
        f(&mut b);
        b.close(at);
        let words = b.0.chunks(8).map(|c| {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            u64::from_ne_bytes(w)
        });
        Pod(words.collect())
    }

    fn w(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }

    fn pad(&mut self) {
        while self.0.len() % 8 != 0 {
            self.0.push(0);
        }
    }

    fn open(&mut self, type_: u32) -> usize {
        let at = self.0.len();
        self.w(0).w(type_);
        at
    }

    fn close(&mut self, at: usize) {
        let size = (self.0.len() - at - 8) as u32;
        self.0[at..at + 4].copy_from_slice(&size.to_ne_bytes());
        self.pad();
    }

    /// Starts property `key`; its value follows.
    pub fn prop(&mut self, key: u32) -> &mut Self {
        self.w(key).w(0)
    }

    pub fn id(&mut self, v: u32) {
        self.w(4).w(T_ID).w(v);
        self.pad();
    }

    pub fn int(&mut self, v: i32) {
        self.w(4).w(T_INT).w(v as u32);
        self.pad();
    }

    pub fn rect(&mut self, w: u32, h: u32) {
        self.w(8).w(T_RECT).w(w).w(h);
    }

    pub fn frac(&mut self, num: u32, denom: u32) {
        self.w(8).w(T_FRAC).w(num).w(denom);
    }

    /// A choice (`CHOICE_RANGE`: default, min, max; `CHOICE_ENUM`: default,
    /// alternatives…; `CHOICE_FLAGS`) over values of `type_`, each given as words.
    pub fn choice(&mut self, kind: u32, type_: u32, values: &[&[u32]]) {
        let at = self.open(T_CHOICE);
        let child = (values.first().map_or(1, |v| v.len()) * 4) as u32;
        self.w(kind).w(0).w(child).w(type_);
        for v in values {
            for x in *v {
                self.w(*x);
            }
        }
        self.close(at);
    }

    pub fn array(&mut self, type_: u32, values: &[u32]) {
        let at = self.open(T_ARRAY);
        self.w(4).w(type_);
        for v in values {
            self.w(*v);
        }
        self.close(at);
    }
}

/// A property value read from a pod: its type and body. A choice reads as its
/// default value.
#[derive(Clone, Copy)]
pub struct Value<'a> {
    pub type_: u32,
    pub body: &'a [u8],
}

impl Value<'_> {
    fn word(&self, i: usize) -> Option<u32> {
        self.body.get(i * 4..i * 4 + 4).map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
    }

    pub fn id(&self) -> Option<u32> {
        matches!(self.type_, T_ID | T_INT).then(|| self.word(0)).flatten()
    }

    pub fn rect(&self) -> Option<(u32, u32)> {
        (self.type_ == T_RECT).then(|| Some((self.word(0)?, self.word(1)?))).flatten()
    }

    #[cfg(test)]
    pub fn frac(&self) -> Option<(u32, u32)> {
        (self.type_ == T_FRAC).then(|| Some((self.word(0)?, self.word(1)?))).flatten()
    }
}

/// The properties of an object pod: (key, value).
pub fn object_props(bytes: &[u8]) -> Vec<(u32, Value<'_>)> {
    let word = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_ne_bytes(b.try_into().unwrap()));
    let mut out = Vec::new();
    let (Some(size), Some(T_OBJECT)) = (word(0), word(4)) else { return out };
    let end = (8 + size as usize).min(bytes.len());
    let mut at = 16;
    while at + 16 <= end {
        let (Some(key), Some(vsize), Some(vtype)) = (word(at), word(at + 8), word(at + 12)) else { break };
        let body_at = at + 16;
        let Some(body) = bytes.get(body_at..body_at + vsize as usize) else { break };
        let value = if vtype == T_CHOICE && body.len() >= 16 {
            let child_size = u32::from_ne_bytes(body[8..12].try_into().unwrap()) as usize;
            let child_type = u32::from_ne_bytes(body[12..16].try_into().unwrap());
            Value { type_: child_type, body: body.get(16..16 + child_size).unwrap_or(&[]) }
        } else {
            Value { type_: vtype, body }
        };
        out.push((key, value));
        at = body_at + (vsize as usize).div_ceil(8) * 8;
    }
    out
}

/// The bytes of a pod PipeWire handed to a callback.
///
/// # Safety
/// `pod` must point to a valid pod for the returned lifetime.
pub unsafe fn pod_bytes<'a>(pod: *const SpaPod) -> &'a [u8] {
    unsafe {
        let size = (*pod).size as usize;
        std::slice::from_raw_parts(pod as *const u8, 8 + size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pods_round_trip() {
        let pod = Builder::object(OBJECT_FORMAT, PARAM_ENUM_FORMAT, |b| {
            b.prop(FORMAT_MEDIA_TYPE).id(MEDIA_VIDEO);
            b.prop(VIDEO_FORMAT).choice(CHOICE_ENUM, T_ID, &[&[VIDEO_BGRX], &[VIDEO_BGRX], &[VIDEO_BGRA]]);
            b.prop(VIDEO_SIZE).rect(1920, 1080);
            b.prop(VIDEO_MAX_FRAMERATE).choice(CHOICE_RANGE, T_FRAC, &[&[60, 1], &[1, 1], &[60, 1]]);
        });
        let bytes = pod.bytes();
        assert_eq!(bytes.len() % 8, 0);
        let props = object_props(bytes);
        assert_eq!(props.len(), 4);
        assert_eq!(props[0].1.id(), Some(MEDIA_VIDEO));
        assert_eq!(props[1].1.id(), Some(VIDEO_BGRX));
        assert_eq!(props[2].1.rect(), Some((1920, 1080)));
        assert_eq!(props[3].1.frac(), Some((60, 1)));
        // The choice of formats (after the object's header, its first property
        // and the second's key): size, type, kind, flags, child size and type.
        let word = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let choice = 8 + 8 + 24 + 8;
        let fields: Vec<u32> = (0..6).map(|i| word(choice + i * 4)).collect();
        assert_eq!(fields, [8 + 8 + 12, T_CHOICE, CHOICE_ENUM, 0, 4, T_ID]);
    }
}
