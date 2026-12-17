//! The pointer's shape. The picture is captured without the pointer; the
//! viewer draws this shape at its own pointer, so moving it never waits for a
//! frame. Shapes are sent at the stream's scale, once each; after that by id.

use super::engine::Emit;
use crate::engine::AgentEvent;
use glide_core::CursorShape;
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo};
use std::collections::HashSet;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

pub enum CursorCmd {
    /// Stream pixels per point of the screen being shown.
    Scale(f64),
    /// A new viewer: it has no shapes yet.
    Reset,
}

/// Watches the pointer's shape until the returned sender is dropped.
pub fn spawn(emit: Emit) -> Sender<CursorCmd> {
    let (tx, rx) = channel::<CursorCmd>();
    let spawned = std::thread::Builder::new().name("cursor".into()).spawn(move || {
        // WindowServer counts shape changes; reading the count is cheap, so it
        // is checked every frame and the shape fetched only when it moves.
        // Without it (it is private), the shape is fetched ten times a second.
        let seed = cursor_seed();
        let poll = Duration::from_millis(if seed.is_some() { 16 } else { 100 });
        let (mut scale, mut force) = (1.0f64, true);
        let mut sent: HashSet<u64> = HashSet::new();
        let (mut last_id, mut last_seed) = (None, None);
        loop {
            match rx.recv_timeout(poll) {
                Ok(CursorCmd::Scale(s)) => {
                    force |= s != scale;
                    scale = s;
                }
                Ok(CursorCmd::Reset) => {
                    sent.clear();
                    last_id = None;
                    force = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let now = seed.map(|f| unsafe { f() });
            if !force && now.is_some() && now == last_seed {
                continue;
            }
            last_seed = now;
            force = false;
            let shape = objc2::rc::autoreleasepool(|_| current(scale)).unwrap_or_else(crate::synthetic::arrow_cursor);
            let id = shape_id(&shape);
            if last_id != Some(id) {
                let first = sent.insert(id);
                emit(AgentEvent::Cursor { id, visible: true, shape: first.then_some(shape) });
                last_id = Some(id);
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("cursor thread: {e}");
    }
    tx
}

type SeedFn = unsafe extern "C" fn() -> i32;

/// `CGSCurrentCursorSeed`, which WindowServer bumps whenever the shape changes.
fn cursor_seed() -> Option<SeedFn> {
    // SAFETY: looks a symbol up; it has this signature where it exists.
    let f = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"CGSCurrentCursorSeed".as_ptr()) };
    (!f.is_null()).then(|| unsafe { std::mem::transmute::<*mut libc::c_void, SeedFn>(f) })
}

/// The system's current pointer, drawn at `scale` pixels per point.
fn current(scale: f64) -> Option<CursorShape> {
    #[allow(deprecated)]
    let cursor = NSCursor::currentSystemCursor()?;
    let image = cursor.image();
    let hot = cursor.hotSpot();
    let size = image.size();
    let w = ((size.width * scale).round() as usize).clamp(1, 256);
    let h = ((size.height * scale).round() as usize).clamp(1, 256);
    let mut rect = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: w as f64, height: h as f64 } };
    // SAFETY: a valid rect; no context or hints.
    let cg = unsafe { image.CGImageForProposedRect_context_hints(&mut rect, None, None) }?;
    let mut rgba = vec![0u8; w * h * 4];
    let space = CGColorSpace::new_device_rgb()?;
    // SAFETY: `rgba` holds w×h RGBA pixels and outlives the context.
    let ctx = unsafe {
        CGBitmapContextCreate(rgba.as_mut_ptr().cast(), w, h, 8, w * 4, Some(&space), CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0)
    }?;
    CGContext::draw_image(Some(&ctx), CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: w as f64, height: h as f64 } }, Some(&cg));
    drop(ctx);
    // Premultiplied to straight alpha.
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Some(CursorShape {
        width: w as u16,
        height: h as u16,
        hot_x: ((hot.x * scale).round() as usize).min(w - 1) as u16,
        hot_y: ((hot.y * scale).round() as usize).min(h - 1) as u16,
        rgba,
    })
}

/// A shape's id: FNV-1a of everything that draws it (as on Windows).
fn shape_id(s: &CursorShape) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in [s.width.to_le_bytes(), s.height.to_le_bytes(), s.hot_x.to_le_bytes(), s.hot_y.to_le_bytes()].concat().iter().chain(&s.rgba) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
