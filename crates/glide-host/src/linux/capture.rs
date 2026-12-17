//! One screen from Mutter as PipeWire frames, in shared memory. The newest
//! frame waits for the engine and older ones go straight back, so a slow
//! encode never builds a queue; the damage of frames passed over adds up so
//! the engine converts only what changed. The pointer's shape and whether
//! it is on this screen come as metadata.

use super::pw::{self, Builder, MetaBitmap, MetaCursor, MetaRegion, Pod, PwBuffer, SpaBuffer, SpaPod};
use super::notify::Notify;
use anyhow::{Result, bail};
use glide_core::CursorShape;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What changed since the engine last converted a frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Damage {
    Nothing,
    All,
    Areas(Vec<MetaRegion>),
}

impl Damage {
    fn add(&mut self, more: Damage) {
        *self = match (std::mem::replace(self, Damage::Nothing), more) {
            (Damage::All, _) | (_, Damage::All) => Damage::All,
            (Damage::Nothing, d) | (d, Damage::Nothing) => d,
            (Damage::Areas(mut a), Damage::Areas(b)) => {
                a.extend(b);
                // Past this many areas, converting everything is as quick.
                if a.len() > 48 { Damage::All } else { Damage::Areas(a) }
            }
        };
    }
}

/// The pointer as the screen's metadata last showed it.
#[derive(Clone, Debug, Default)]
pub struct Pointer {
    /// Over this screen.
    pub here: bool,
    /// Over this screen and shown (an app can hide it).
    pub visible: bool,
    /// A new picture, when it changed.
    pub shape: Option<CursorShape>,
}

/// What one buffer's cursor metadata says.
enum Sprite {
    /// Not over this screen.
    Away,
    /// Moved; the picture is the one sent before.
    Moved,
    /// Over this screen but hidden.
    Hidden,
    Shape(CursorShape),
}

struct Held(*mut PwBuffer);

// SAFETY: a dequeued buffer belongs to us until it is queued again; it is
// only touched with the loop's lock held.
unsafe impl Send for Held {}

#[derive(Default)]
struct State {
    size: Option<(u32, u32)>,
    format: u32,
    frame: Option<Held>,
    damage: Damage,
    pointer: Option<Pointer>,
    /// The last picture Mutter sent was empty: the pointer stays hidden
    /// until a new one comes.
    hidden: bool,
    error: Option<String>,
    /// Buffers seen, and whether what they say about the pointer was logged.
    buffers: u32,
    pointer_logged: bool,
    /// Mutter sent a picture of the pointer; until then an arrow stands in,
    /// drawn at this scale (0: not yet).
    real_pointer: bool,
    arrow_scale: u32,
}

impl Default for Damage {
    fn default() -> Self {
        Damage::Nothing
    }
}

struct Shared {
    stream: AtomicPtr<c_void>,
    st: Mutex<State>,
    wake: Arc<Notify>,
}

/// A frame lent to the engine while the loop's lock is held.
pub struct Frame<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: u32,
    pub height: u32,
    pub damage: Damage,
}

pub struct Screen {
    stream: pw::Stream<Shared>,
}

static EVENTS: pw::StreamEvents = pw::StreamEvents {
    version: pw::STREAM_EVENTS_VERSION,
    destroy: None,
    state_changed: Some(on_state),
    control_info: None,
    io_changed: None,
    param_changed: Some(on_param),
    add_buffer: None,
    remove_buffer: Some(on_remove),
    process: Some(on_process),
    drained: None,
    command: None,
    trigger_done: None,
};

/// What the screen's stream asks for: a size for a virtual monitor (a real
/// one has its own), and at most `fps` frames a second.
pub fn formats(size: Option<(u32, u32)>, fps: u32) -> Vec<Pod> {
    let fps = fps.clamp(1, 240);
    let one = |format: u32| {
        Builder::object(pw::OBJECT_FORMAT, pw::PARAM_ENUM_FORMAT, |b| {
            b.prop(pw::FORMAT_MEDIA_TYPE).id(pw::MEDIA_VIDEO);
            b.prop(pw::FORMAT_MEDIA_SUBTYPE).id(pw::SUBTYPE_RAW);
            b.prop(pw::VIDEO_FORMAT).id(format);
            match size {
                Some((w, h)) => b.prop(pw::VIDEO_SIZE).rect(w, h),
                None => b.prop(pw::VIDEO_SIZE).choice(pw::CHOICE_RANGE, pw::T_RECT, &[&[1920, 1080], &[1, 1], &[16384, 16384]]),
            }
            b.prop(pw::VIDEO_FRAMERATE).frac(0, 1);
            b.prop(pw::VIDEO_MAX_FRAMERATE).choice(pw::CHOICE_RANGE, pw::T_FRAC, &[&[fps, 1], &[1, 1], &[fps, 1]]);
        })
    };
    vec![one(pw::VIDEO_BGRX), one(pw::VIDEO_BGRA)]
}

/// Shared memory buffers with the metadata Mutter fills in.
fn buffer_params() -> Vec<Pod> {
    let meta = |kind: u32, size: &dyn Fn(&mut Builder)| {
        Builder::object(pw::OBJECT_PARAM_META, pw::PARAM_META, |b| {
            b.prop(pw::META_TYPE).id(kind);
            b.prop(pw::META_SIZE);
            size(b);
        })
    };
    let region = std::mem::size_of::<MetaRegion>() as i32;
    let (c_def, c_min, c_max) = (pw::cursor_meta_size(64, 64), pw::cursor_meta_size(1, 1), pw::cursor_meta_size(1024, 1024));
    vec![
        Builder::object(pw::OBJECT_PARAM_BUFFERS, pw::PARAM_BUFFERS, |b| {
            let types = (1 << pw::DATA_MEM_FD) | (1 << pw::DATA_MEM_PTR);
            b.prop(pw::BUFFERS_DATA_TYPE).choice(pw::CHOICE_FLAGS, pw::T_INT, &[&[types]]);
        }),
        meta(pw::META_HEADER, &|b| b.int(32)),
        meta(pw::META_VIDEO_CROP, &|b| b.int(region)),
        meta(pw::META_CURSOR, &|b| b.choice(pw::CHOICE_RANGE, pw::T_INT, &[&[c_def as u32], &[c_min as u32], &[c_max as u32]])),
        meta(pw::META_VIDEO_DAMAGE, &|b| b.choice(pw::CHOICE_RANGE, pw::T_INT, &[&[(region * 32) as u32], &[region as u32], &[(region * 32) as u32]])),
    ]
}

impl Screen {
    /// Connects to Mutter's stream `node`.
    pub fn open(lp: &Arc<pw::Loop>, node: u32, size: Option<(u32, u32)>, fps: u32, wake: Arc<Notify>) -> Result<Screen> {
        let shared = Shared { stream: AtomicPtr::new(std::ptr::null_mut()), st: Mutex::new(State::default()), wake };
        let props = [("media.type", "Video"), ("media.category", "Capture"), ("media.role", "Screen"), ("node.name", "glide-screen")];
        let stream = pw::Stream::new(lp, "glide-screen", &props, &EVENTS, shared)?;
        stream.data().stream.store(stream.raw(), Ordering::Release);
        stream.connect(node, pw::STREAM_FLAG_AUTOCONNECT | pw::STREAM_FLAG_MAP_BUFFERS, &formats(size, fps))?;
        Ok(Screen { stream })
    }

    /// The negotiated size, once known.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.stream.data().st.lock().unwrap().size
    }

    pub fn error(&self) -> Option<String> {
        self.stream.data().st.lock().unwrap().error.clone()
    }

    /// The pointer's news since the last call.
    pub fn take_pointer(&self) -> Option<Pointer> {
        self.stream.data().st.lock().unwrap().pointer.take()
    }

    pub fn has_frame(&self) -> bool {
        self.stream.data().st.lock().unwrap().frame.is_some()
    }

    /// Lends the newest frame to `f` and gives it back to PipeWire after.
    /// None when no frame came since the last one.
    pub fn with_frame<R>(&self, f: impl FnOnce(Frame) -> R) -> Option<R> {
        let lp = self.stream.lp().clone();
        let _g = lp.lock();
        let raw = self.stream.raw();
        let (held, damage, size, format) = {
            let mut st = self.stream.data().st.lock().unwrap();
            let held = st.frame.take()?;
            (held, std::mem::take(&mut st.damage), st.size, st.format)
        };
        let result = unsafe { lend(held.0, damage, size, format) }.map(f);
        pw::queue(raw, held.0);
        result
    }

    /// Asks a virtual monitor for a new size (and frame rate): Mutter resizes
    /// it as the stream renegotiates.
    pub fn resize(&self, size: (u32, u32), fps: u32) {
        let _g = self.stream.lp().lock();
        pw::Stream::<Shared>::update_params_locked(self.stream.raw(), &formats(Some(size), fps));
    }
}

/// The picture in a buffer, when it has one.
///
/// # Safety
/// `b` must be dequeued and not given back yet, with the loop's lock held.
unsafe fn lend<'a>(b: *mut PwBuffer, damage: Damage, size: Option<(u32, u32)>, format: u32) -> Option<Frame<'a>> {
    let (w, h) = size?;
    if !matches!(format, pw::VIDEO_BGRX | pw::VIDEO_BGRA) {
        return None;
    }
    unsafe {
        let sb = (*b).buffer;
        let d = &*(*sb).datas;
        let chunk = &*d.chunk;
        let stride = if chunk.stride > 0 { chunk.stride as usize } else { w as usize * 4 };
        let len = stride * h as usize;
        let offset = (chunk.offset % d.maxsize.max(1)) as usize;
        if d.data.is_null() || offset + len > d.maxsize as usize {
            return None;
        }
        let data = std::slice::from_raw_parts((d.data as *const u8).add(offset), len);
        Some(Frame { data, stride, width: w, height: h, damage })
    }
}

fn shared<'a>(data: *mut c_void) -> &'a Shared {
    unsafe { &*(data as *const Shared) }
}

unsafe extern "C" fn on_state(data: *mut c_void, old: c_int, new: c_int, error: *const c_char) {
    let sh = shared(data);
    let stopped = new == pw::STATE_ERROR || (new == pw::STATE_UNCONNECTED && old != pw::STATE_UNCONNECTED);
    if stopped {
        let why = if error.is_null() { "the screen's stream stopped".to_string() } else { unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned() };
        sh.st.lock().unwrap().error = Some(why);
        sh.wake.bump();
    }
}

unsafe extern "C" fn on_param(data: *mut c_void, id: u32, pod: *const SpaPod) {
    if id != pw::PARAM_FORMAT || pod.is_null() {
        return;
    }
    let sh = shared(data);
    let props = pw::object_props(unsafe { pw::pod_bytes(pod) });
    let mut size = None;
    let mut format = 0;
    for (key, value) in &props {
        match *key {
            pw::VIDEO_SIZE => size = value.rect(),
            pw::VIDEO_FORMAT => format = value.id().unwrap_or(0),
            _ => {}
        }
    }
    {
        let mut st = sh.st.lock().unwrap();
        st.size = size;
        st.format = format;
        st.damage = Damage::All;
    }
    pw::Stream::<Shared>::update_params_locked(sh.stream.load(Ordering::Acquire), &buffer_params());
    sh.wake.bump();
}

unsafe extern "C" fn on_remove(data: *mut c_void, b: *mut PwBuffer) {
    let sh = shared(data);
    let mut st = sh.st.lock().unwrap();
    if st.frame.as_ref().is_some_and(|h| h.0 == b) {
        st.frame = None;
        st.damage = Damage::All;
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    let sh = shared(data);
    let raw = sh.stream.load(Ordering::Acquire);
    let mut news = false;
    let mut st = sh.st.lock().unwrap();
    loop {
        let b = pw::dequeue(raw);
        if b.is_null() {
            break;
        }
        news = true;
        let sb = unsafe { (*b).buffer };
        st.buffers = st.buffers.saturating_add(1);
        if !st.pointer_logged {
            // Once: whether Mutter describes the pointer, for diagnosis.
            match unsafe { pointer_meta(sb) } {
                Some(what) => {
                    st.pointer_logged = true;
                    tracing::info!("screen: pointer {what}");
                }
                None if st.buffers == 120 => {
                    st.pointer_logged = true;
                    tracing::info!("screen: no pointer metadata in 120 buffers");
                }
                None => {}
            }
        }
        if let Some(mut sprite) = unsafe { read_pointer(sb) } {
            match sprite {
                Sprite::Shape(_) => st.real_pointer = true,
                // GNOME without a pointing device, as on a server, never
                // shows its pointer, and viewers still need one.
                Sprite::Hidden | Sprite::Moved if !st.real_pointer => {
                    let scale = ARROW_SCALE.load(Ordering::Relaxed).clamp(100, 300);
                    if st.arrow_scale != scale {
                        if st.arrow_scale == 0 {
                            tracing::info!("screen: GNOME shows no pointer; viewers get an arrow");
                        }
                        st.arrow_scale = scale;
                        sprite = Sprite::Shape(arrow(scale));
                    } else {
                        st.hidden = false;
                        sprite = Sprite::Moved;
                    }
                }
                _ => {}
            }
            // A picture not taken yet stays news.
            let pending = st.pointer.take().and_then(|old| old.shape);
            st.pointer = Some(match sprite {
                Sprite::Away => Pointer { here: false, visible: false, shape: pending },
                Sprite::Moved => Pointer { here: true, visible: !st.hidden, shape: pending },
                Sprite::Hidden => {
                    st.hidden = true;
                    Pointer { here: true, visible: false, shape: pending }
                }
                Sprite::Shape(s) => {
                    st.hidden = false;
                    Pointer { here: true, visible: true, shape: Some(s) }
                }
            });
        }
        if unsafe { has_picture(sb) } {
            let size = st.size.unwrap_or((0, 0));
            st.damage.add(unsafe { damage_of(sb, size) });
            if let Some(old) = st.frame.replace(Held(b)) {
                pw::queue(raw, old.0);
            }
        } else {
            pw::queue(raw, b);
        }
    }
    drop(st);
    if news {
        sh.wake.bump();
    }
}

/// Mutter sends buffers with only the pointer's news, marked empty.
unsafe fn has_picture(sb: *const SpaBuffer) -> bool {
    unsafe {
        let b = &*sb;
        if b.n_datas == 0 || b.datas.is_null() {
            return false;
        }
        let d = &*b.datas;
        if d.data.is_null() || d.chunk.is_null() {
            return false;
        }
        let c = &*d.chunk;
        c.size > 0 && c.flags & pw::CHUNK_FLAG_CORRUPTED == 0
    }
}

unsafe fn damage_of(sb: *const SpaBuffer, (w, h): (u32, u32)) -> Damage {
    let Some((ptr, size)) = (unsafe { pw::find_meta(sb, pw::META_VIDEO_DAMAGE, std::mem::size_of::<MetaRegion>()) }) else {
        return Damage::All;
    };
    let n = size / std::mem::size_of::<MetaRegion>();
    let regions = unsafe { std::slice::from_raw_parts(ptr as *const MetaRegion, n) };
    let mut out = Vec::new();
    for r in regions {
        if r.w == 0 || r.h == 0 {
            break;
        }
        if r.x <= 0 && r.y <= 0 && r.w >= w && r.h >= h {
            return Damage::All;
        }
        out.push(*r);
    }
    if out.is_empty() { Damage::All } else { Damage::Areas(out) }
}

const BITMAP_RGBA: u32 = 11;
const BITMAP_BGRA: u32 = 12;

/// What a buffer's pointer metadata holds, once it holds anything.
unsafe fn pointer_meta(sb: *const SpaBuffer) -> Option<String> {
    let (ptr, size) = unsafe { pw::find_meta(sb, pw::META_CURSOR, std::mem::size_of::<MetaCursor>()) }?;
    let c = unsafe { &*(ptr as *const MetaCursor) };
    if c.id == 0 {
        return None;
    }
    let at = c.bitmap_offset as usize;
    let bitmap = if at >= std::mem::size_of::<MetaCursor>() && at + std::mem::size_of::<MetaBitmap>() <= size {
        let bm = unsafe { &*((ptr as *const u8).add(at) as *const MetaBitmap) };
        format!("a {}x{} picture (format {})", bm.w, bm.h, bm.format)
    } else {
        "no picture".to_string()
    };
    Some(format!("at {},{} with {bitmap}, metadata of {size} bytes", c.x, c.y))
}

/// The pointer as this buffer's metadata shows it. Mutter sends the
/// picture when it changes and only the position otherwise.
unsafe fn read_pointer(sb: *const SpaBuffer) -> Option<Sprite> {
    let (ptr, size) = unsafe { pw::find_meta(sb, pw::META_CURSOR, std::mem::size_of::<MetaCursor>()) }?;
    let c = unsafe { &*(ptr as *const MetaCursor) };
    if c.id == 0 {
        return Some(Sprite::Away);
    }
    let at = c.bitmap_offset as usize;
    if at >= std::mem::size_of::<MetaCursor>() && at + std::mem::size_of::<MetaBitmap>() <= size {
        let bm = unsafe { &*((ptr as *const u8).add(at) as *const MetaBitmap) };
        let (w, h) = (bm.w as usize, bm.h as usize);
        if w == 0 || h == 0 {
            return Some(Sprite::Hidden);
        }
        let stride = if bm.stride > 0 { bm.stride as usize } else { w * 4 };
        let start = at + bm.offset as usize;
        if !matches!(bm.format, BITMAP_RGBA | BITMAP_BGRA) || w > 1024 || h > 1024 || start + stride * h > size {
            return Some(Sprite::Moved);
        }
        let px = unsafe { std::slice::from_raw_parts((ptr as *const u8).add(start), stride * h) };
        let mut rgba = Vec::with_capacity(w * h * 4);
        for row in px.chunks_exact(stride).take(h) {
            for q in row[..w * 4].chunks_exact(4) {
                let (r, g, b, a) = if bm.format == BITMAP_RGBA { (q[0], q[1], q[2], q[3]) } else { (q[2], q[1], q[0], q[3]) };
                // Mutter's pictures are premultiplied; the Mac wants straight alpha.
                let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8 };
                rgba.extend_from_slice(&[un(r), un(g), un(b), a]);
            }
        }
        return Some(Sprite::Shape(CursorShape {
            width: w as u16,
            height: h as u16,
            hot_x: c.hot_x.clamp(0, w as i32 - 1) as u16,
            hot_y: c.hot_y.clamp(0, h as i32 - 1) as u16,
            rgba,
        }));
    }
    Some(Sprite::Moved)
}

/// The scale of the virtual monitor, in percent, for the arrow that stands
/// in for a pointer GNOME doesn't show.
pub static ARROW_SCALE: AtomicU32 = AtomicU32::new(100);

/// A plain arrow, black with a white edge as GNOME draws its own, its tip
/// the hot spot.
fn arrow(scale_percent: u32) -> CursorShape {
    // The outline in 1x pixels, the tip at the origin.
    const OUTLINE: [(f32, f32); 7] = [(0.0, 0.0), (0.0, 15.5), (3.8, 12.0), (6.4, 18.0), (8.8, 17.0), (6.3, 11.2), (11.2, 11.2)];
    const N: u32 = 4;
    let s = scale_percent.clamp(100, 300) as f32 / 100.0;
    let (w, h) = ((14.0 * s).ceil() as usize, (21.0 * s).ceil() as usize);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let (mut white, mut black) = (0u32, 0u32);
            for i in 0..N * N {
                // Samples spread over the pixel; the edge is a pixel wide
                // all round, so the tip sits one pixel in.
                let px = (x as f32 + ((i % N) as f32 + 0.5) / N as f32) / s - 1.0;
                let py = (y as f32 + ((i / N) as f32 + 0.5) / N as f32) / s - 1.0;
                if inside(&OUTLINE, px, py) {
                    black += 1;
                } else if edge_distance(&OUTLINE, px, py) <= 1.0 {
                    white += 1;
                }
            }
            let a = (white + black) * 255 / (N * N);
            let v = if white + black == 0 { 0 } else { white * 255 / (white + black) };
            rgba.extend_from_slice(&[v as u8, v as u8, v as u8, a as u8]);
        }
    }
    let hot = s.round() as u16;
    CursorShape { width: w as u16, height: h as u16, hot_x: hot, hot_y: hot, rgba }
}

/// Whether a point is inside a polygon (even-odd).
fn inside(poly: &[(f32, f32)], x: f32, y: f32) -> bool {
    let mut c = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let ((xi, yi), (xj, yj)) = (poly[i], poly[j]);
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            c = !c;
        }
        j = i;
    }
    c
}

/// The distance from a point to a polygon's nearest edge.
fn edge_distance(poly: &[(f32, f32)], x: f32, y: f32) -> f32 {
    let mut best = f32::MAX;
    for i in 0..poly.len() {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[(i + 1) % poly.len()];
        let (dx, dy) = (bx - ax, by - ay);
        let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (ex, ey) = (ax + t * dx - x, ay + t * dy - y);
        best = best.min((ex * ex + ey * ey).sqrt());
    }
    best
}

/// Waits until the screen's stream knows its size, or fails.
pub fn wait_ready(screen: &Screen, wake: &Notify, timeout: Duration) -> Result<(u32, u32)> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let seen = wake.seen();
        if let Some(e) = screen.error() {
            bail!("{e}");
        }
        if let Some(size) = screen.size() {
            return Ok(size);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            bail!("the screen's stream didn't start");
        }
        wake.wait(seen, left.min(Duration::from_millis(100)));
    }
}

#[cfg(test)]
mod tests {
    use super::arrow;

    #[test]
    fn the_stand_in_arrow_is_black_edged_in_white() {
        let a = arrow(100);
        assert_eq!((a.width, a.height, a.hot_x, a.hot_y), (14, 21, 1, 1));
        assert_eq!(a.rgba.len(), 14 * 21 * 4);
        let px = |x: usize, y: usize| &a.rgba[(y * 14 + x) * 4..][..4];
        // Inside the head: black and opaque. At the edge: white. Beside the
        // tail: clear.
        assert_eq!(px(3, 8), [0, 0, 0, 255]);
        assert!(px(0, 8)[0] > 200 && px(0, 8)[3] > 200);
        assert_eq!(px(12, 3)[3], 0);
        assert_eq!(px(2, 19)[3], 0);
        // Twice the scale, twice the size.
        let b = arrow(200);
        assert_eq!((b.width, b.height, b.hot_x), (28, 42, 2));
    }
}
