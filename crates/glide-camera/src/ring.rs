//! The camera pictures shared between the Glide agent, which decodes the
//! Mac's camera, and the camera source in Windows' Frame Server, which hands
//! them to apps. One named shared memory section: a header, then a few NV12
//! picture slots, each guarded by a sequence number so the reader never
//! takes a half-written picture.
//!
//! This file is part of both glide-camera and glide-host (`#[path]`), so the
//! two always agree on the layout.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// The section's name (created by the agent as SYSTEM, opened by Frame Server).
pub const NAME: &str = "Global\\GlideCameraFrames";
pub const MAGIC: u32 = 0x4D43_4C47; // "GLCM"
pub const VERSION: u32 = 1;
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1080;
pub const SLOT_BYTES: usize = (MAX_WIDTH * MAX_HEIGHT * 3 / 2) as usize;
pub const SLOTS: usize = 3;
pub const HEADER_BYTES: usize = 4096;
pub const TOTAL_BYTES: usize = HEADER_BYTES + SLOTS * SLOT_BYTES;
/// A picture older than this is stale: the Mac stopped sending.
pub const STALE_MS: u64 = 1500;

#[repr(C)]
pub struct Slot {
    /// Odd while the writer is filling the slot.
    pub seq: AtomicU32,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub _pad: u32,
}

#[repr(C)]
pub struct Header {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    /// Writer: the newest complete slot plus one; 0 before the first picture.
    pub latest: AtomicU32,
    pub _pad0: u32,
    /// Writer: pictures written so far.
    pub frames: AtomicU64,
    /// Writer: GetTickCount64 when the newest picture was written.
    pub written_ms: AtomicU64,
    pub slots: [Slot; SLOTS],
    /// Reader: GetTickCount64 when an app last took a picture; 0 when no app
    /// is using the camera.
    pub read_ms: AtomicU64,
    /// Reader: the size an app asked for, width << 32 | height.
    pub want_size: AtomicU64,
    /// Reader: the frame rate an app asked for.
    pub want_fps: AtomicU32,
}

const _: () = assert!(std::mem::size_of::<Header>() <= HEADER_BYTES);

/// A mapped view of the section.
pub struct Ring {
    base: *mut u8,
}

// The section is shared memory; every field shared between processes is atomic.
unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

impl Ring {
    /// # Safety
    /// `base` must point to a mapped view of at least `TOTAL_BYTES` that
    /// outlives the `Ring`.
    pub unsafe fn new(base: *mut u8) -> Ring {
        Ring { base }
    }

    pub fn header(&self) -> &Header {
        unsafe { &*(self.base as *const Header) }
    }

    fn slot_ptr(&self, i: usize) -> *mut u8 {
        unsafe { self.base.add(HEADER_BYTES + i * SLOT_BYTES) }
    }

    /// Writer: set up a new section (or reset writer fields after an agent
    /// restart while keeping any live reader demand intact).
    pub fn init(&self) {
        let h = self.header();
        h.latest.store(0, Ordering::Relaxed);
        h.written_ms.store(0, Ordering::Relaxed);
        h.version.store(VERSION, Ordering::Relaxed);
        h.magic.store(MAGIC, Ordering::Release);
    }

    /// Writer: clear the newest picture when disconnecting so apps don't hold
    /// a frozen frame until `STALE_MS` elapses.
    pub fn mark_writer_stopped(&self) {
        let h = self.header();
        h.written_ms.store(0, Ordering::Release);
        h.latest.store(0, Ordering::Release);
    }

    pub fn valid(&self) -> bool {
        let h = self.header();
        h.magic.load(Ordering::Acquire) == MAGIC && h.version.load(Ordering::Relaxed) == VERSION
    }

    /// Writer: store an NV12 picture of `width` × `height` (even, at most
    /// the maximum), filled in by `fill` into a tightly packed buffer.
    pub fn write(&self, width: u32, height: u32, now_ms: u64, fill: impl FnOnce(&mut [u8])) -> bool {
        if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT || width % 2 == 1 || height % 2 == 1 {
            return false;
        }
        let h = self.header();
        let latest = h.latest.load(Ordering::Acquire) as usize;
        let i = latest % SLOTS; // the slot after the newest one
        let slot = &h.slots[i];
        let seq = slot.seq.load(Ordering::Relaxed);
        let seq = if seq % 2 == 1 { seq.wrapping_add(1) } else { seq };
        slot.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        slot.width.store(width, Ordering::Relaxed);
        slot.height.store(height, Ordering::Relaxed);
        let len = (width * height * 3 / 2) as usize;
        let buf = unsafe { std::slice::from_raw_parts_mut(self.slot_ptr(i), len) };
        fill(buf);
        fence(Ordering::Release);
        slot.seq.store(seq.wrapping_add(2), Ordering::Release);
        h.latest.store(i as u32 + 1, Ordering::Release);
        h.frames.fetch_add(1, Ordering::Relaxed);
        h.written_ms.store(now_ms, Ordering::Release);
        true
    }

    /// Reader: copy the newest picture into `out`. Returns its size and
    /// number, or None when there is none or it is stale.
    pub fn read(&self, now_ms: u64, out: &mut Vec<u8>) -> Option<(u32, u32, u64)> {
        let h = self.header();
        if !self.valid() {
            return None;
        }
        for _ in 0..4 {
            let latest = h.latest.load(Ordering::Acquire) as usize;
            if latest == 0 || latest > SLOTS {
                return None;
            }
            if now_ms.saturating_sub(h.written_ms.load(Ordering::Acquire)) > STALE_MS {
                return None;
            }
            let frames = h.frames.load(Ordering::Relaxed);
            let i = latest - 1;
            let slot = &h.slots[i];
            let before = slot.seq.load(Ordering::Acquire);
            if before % 2 == 1 {
                continue;
            }
            let (w, ht) = (slot.width.load(Ordering::Relaxed), slot.height.load(Ordering::Relaxed));
            if w == 0 || ht == 0 || w > MAX_WIDTH || ht > MAX_HEIGHT {
                return None;
            }
            let len = (w * ht * 3 / 2) as usize;
            out.resize(len, 0);
            unsafe { std::ptr::copy_nonoverlapping(self.slot_ptr(i), out.as_mut_ptr(), len) };
            fence(Ordering::Acquire);
            if slot.seq.load(Ordering::Relaxed) == before {
                return Some((w, ht, frames));
            }
        }
        None
    }

    /// Reader: an app is taking pictures of this size and rate.
    pub fn mark_read(&self, now_ms: u64, width: u32, height: u32, fps: u32) {
        let h = self.header();
        h.want_size.store(((width as u64) << 32) | height as u64, Ordering::Relaxed);
        h.want_fps.store(fps, Ordering::Relaxed);
        h.read_ms.store(now_ms.max(1), Ordering::Release);
    }

    /// Reader: no app is taking pictures any more.
    pub fn mark_stopped(&self) {
        self.header().read_ms.store(0, Ordering::Release);
    }

    /// Writer: the size and rate an app is taking pictures at, if one is.
    pub fn demand(&self, now_ms: u64) -> Option<(u32, u32, u32)> {
        let h = self.header();
        let at = h.read_ms.load(Ordering::Acquire);
        if at == 0 || now_ms.saturating_sub(at) > 2000 {
            return None;
        }
        let size = h.want_size.load(Ordering::Relaxed);
        Some(((size >> 32) as u32, size as u32, h.want_fps.load(Ordering::Relaxed)))
    }
}

/// Scale an NV12 picture to another size with aspect-preserving center-crop
/// and bilinear interpolation (so 16:9 never stretches faces into 4:3, and
/// edges stay crisp). `dst` rows are `pitch` bytes apart, luma rows first,
/// then interleaved UV chroma rows.
pub fn scale_nv12(src: &[u8], sw: u32, sh: u32, dst: &mut [u8], dw: u32, dh: u32, pitch: usize) -> bool {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    if src.len() < sw * sh * 3 / 2 || dst.len() < pitch * dh * 3 / 2 || pitch < dw || sw < 2 || sh < 2 || dw < 2 || dh < 2 {
        return false;
    }
    if sw == dw && sh == dh {
        for y in 0..dh * 3 / 2 {
            dst[y * pitch..y * pitch + dw].copy_from_slice(&src[y * sw..y * sw + dw]);
        }
        return true;
    }
    // Center-crop the source to the destination aspect ratio (even-aligned for 4:2:0).
    let (cx, cy, cw, ch) = if sw * dh > dw * sh {
        let cw = ((sh * dw / dh) & !1).clamp(2, sw);
        (((sw - cw) / 2) & !1, 0, cw, sh)
    } else if dw * sh > sw * dh {
        let ch = ((sw * dh / dw) & !1).clamp(2, sh);
        (0, ((sh - ch) / 2) & !1, sw, ch)
    } else {
        (0, 0, sw, sh)
    };

    // 16.16 fixed-point bilinear luma.
    let step_x = ((cw as u64) << 16) / dw as u64;
    let step_y = ((ch as u64) << 16) / dh as u64;
    let max_x = cx + cw - 1;
    let max_y = cy + ch - 1;
    for y in 0..dh {
        let fy = ((y as u64 * step_y) + (step_y >> 1)).saturating_sub(32768);
        let sy0 = (cy + (fy >> 16) as usize).min(max_y);
        let sy1 = (sy0 + 1).min(max_y);
        let wy = ((fy & 0xFFFF) >> 8) as u32;
        let wy0 = 256 - wy;
        let r0 = &src[sy0 * sw..sy0 * sw + sw];
        let r1 = &src[sy1 * sw..sy1 * sw + sw];
        let out = &mut dst[y * pitch..y * pitch + dw];
        let mut fx = (step_x >> 1).saturating_sub(32768);
        for o in out.iter_mut() {
            let sx0 = (cx + (fx >> 16) as usize).min(max_x);
            let sx1 = (sx0 + 1).min(max_x);
            let wx = ((fx & 0xFFFF) >> 8) as u32;
            let wx0 = 256 - wx;
            let top = r0[sx0] as u32 * wx0 + r0[sx1] as u32 * wx;
            let bot = r1[sx0] as u32 * wx0 + r1[sx1] as u32 * wx;
            *o = ((top * wy0 + bot * wy + 32768) >> 16) as u8;
            fx += step_x;
        }
    }

    // 16.16 fixed-point bilinear UV chroma (half resolution in both axes).
    let (suv, duv) = (&src[sw * sh..], pitch * dh);
    let (scx, scy, scw, sch) = (cx / 2, cy / 2, (cw / 2).max(1), (ch / 2).max(1));
    let (dcw, dch) = ((dw / 2).max(1), (dh / 2).max(1));
    let cstep_x = ((scw as u64) << 16) / dcw as u64;
    let cstep_y = ((sch as u64) << 16) / dch as u64;
    let cmax_x = scx + scw - 1;
    let cmax_y = scy + sch - 1;
    for y in 0..dch {
        let fy = ((y as u64 * cstep_y) + (cstep_y >> 1)).saturating_sub(32768);
        let sy0 = (scy + (fy >> 16) as usize).min(cmax_y);
        let sy1 = (sy0 + 1).min(cmax_y);
        let wy = ((fy & 0xFFFF) >> 8) as u32;
        let wy0 = 256 - wy;
        let r0 = &suv[sy0 * sw..sy0 * sw + sw];
        let r1 = &suv[sy1 * sw..sy1 * sw + sw];
        let out = &mut dst[duv + y * pitch..duv + y * pitch + dw];
        let mut fx = (cstep_x >> 1).saturating_sub(32768);
        for x in 0..dcw {
            let sx0 = (scx + (fx >> 16) as usize).min(cmax_x) * 2;
            let sx1 = ((scx + (fx >> 16) as usize) + 1).min(cmax_x) * 2;
            let wx = ((fx & 0xFFFF) >> 8) as u32;
            let wx0 = 256 - wx;
            let tu = r0[sx0] as u32 * wx0 + r0[sx1] as u32 * wx;
            let bu = r1[sx0] as u32 * wx0 + r1[sx1] as u32 * wx;
            out[x * 2] = ((tu * wy0 + bu * wy + 32768) >> 16) as u8;
            let tv = r0[sx0 + 1] as u32 * wx0 + r0[sx1 + 1] as u32 * wx;
            let bv = r1[sx0 + 1] as u32 * wx0 + r1[sx1 + 1] as u32 * wx;
            out[x * 2 + 1] = ((tv * wy0 + bv * wy + 32768) >> 16) as u8;
            fx += cstep_x;
        }
    }
    true
}

/// A black picture, for when the Mac isn't sending.
pub fn black_nv12(dst: &mut [u8], w: u32, h: u32, pitch: usize) {
    let (w, h) = (w as usize, h as usize);
    for y in 0..h * 3 / 2 {
        if let Some(row) = dst.get_mut(y * pitch..y * pitch + w) {
            row.fill(if y < h { 16 } else { 128 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read() {
        let mut mem = vec![0u64; TOTAL_BYTES / 8];
        let ring = unsafe { Ring::new(mem.as_mut_ptr() as *mut u8) };
        ring.init();
        let mut out = Vec::new();
        assert!(ring.read(1000, &mut out).is_none());
        assert!(ring.write(4, 2, 1000, |b| b.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])));
        assert_eq!(ring.read(1100, &mut out), Some((4, 2, 1)));
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert!(ring.read(1000 + STALE_MS + 1, &mut out).is_none(), "stale pictures aren't shown");
        assert!(!ring.write(3, 2, 1000, |_| {}), "odd sizes are refused");
        ring.mark_read(5000, 1280, 720, 30);
        assert_eq!(ring.demand(5500), Some((1280, 720, 30)));
        assert_eq!(ring.demand(8000), None);
        ring.mark_stopped();
        assert_eq!(ring.demand(5500), None);
    }

    #[test]
    fn scales_bilinear_and_center_crops() {
        // Uniform NV12 frame stays exact through bilinear scaling.
        let mut src = vec![0u8; 8 * 8 * 3 / 2];
        src[..64].fill(140);
        for uv in src[64..].chunks_exact_mut(2) {
            uv[0] = 90;
            uv[1] = 180;
        }
        let mut dst = vec![0u8; 4 * 4 * 3 / 2];
        assert!(scale_nv12(&src, 8, 8, &mut dst, 4, 4, 4));
        assert!(dst[..16].iter().all(|&v| v == 140));
        assert!(dst[16..].chunks_exact(2).all(|uv| uv == [90, 180]));

        // Aspect-preserving center-crop: 16x8 (2:1) cropped to 4x4 (1:1) takes
        // the middle columns x=4..12, ignoring bright left/right margins.
        let mut wide = vec![0u8; 16 * 8 * 3 / 2];
        for y in 0..8 {
            for x in 0..16 {
                wide[y * 16 + x] = if (4..12).contains(&x) { 200 } else { 20 };
            }
        }
        wide[128..].fill(128);
        let mut sq = vec![0u8; 4 * 4 * 3 / 2];
        assert!(scale_nv12(&wide, 16, 8, &mut sq, 4, 4, 4));
        assert!(sq[..16].iter().all(|&v| v == 200), "got {:?}", &sq[..16]);
    }
}
