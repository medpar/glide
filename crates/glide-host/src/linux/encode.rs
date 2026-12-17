//! The picture being sent (I420, updated only where the screen changed) and
//! the encoder that turns it into H.264: the GPU's through GStreamer and
//! VA-API when there is one, else OpenH264.

use super::capture::{Damage, Frame};
use super::gst;
use crate::h264::SoftEncoder;
use anyhow::Result;
use tracing::{info, warn};

/// A screen's picture in I420 (BT.709, limited range), even-sized.
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// The planes hold a whole picture.
    valid: bool,
}

impl Picture {
    pub fn new(w: usize, h: usize) -> Picture {
        let (w, h) = (w & !1, h & !1);
        Picture { w, h, y: vec![16; w * h], u: vec![128; w * h / 4], v: vec![128; w * h / 4], valid: false }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.w as u32, self.h as u32)
    }

    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Takes in a captured frame, converting only what changed since the
    /// last one. A new size starts over.
    pub fn update(&mut self, f: &Frame) {
        let (w, h) = ((f.width & !1) as usize, (f.height & !1) as usize);
        if (w, h) != (self.w, self.h) {
            *self = Picture::new(w, h);
        }
        if w == 0 || h == 0 || f.data.len() < f.stride * (h - 1) + w * 4 {
            return;
        }
        match &f.damage {
            Damage::Areas(areas) if self.valid => {
                for r in areas {
                    // Whole 2×2 blocks, as the colour planes count them.
                    let x0 = (r.x.max(0) as usize & !1).min(w);
                    let y0 = (r.y.max(0) as usize & !1).min(h);
                    let x1 = ((r.x.max(0) as usize + r.w as usize + 1) & !1).min(w);
                    let y1 = ((r.y.max(0) as usize + r.h as usize + 1) & !1).min(h);
                    if x1 > x0 && y1 > y0 {
                        self.convert(f.data, f.stride, x0, y0, x1 - x0, y1 - y0);
                    }
                }
            }
            Damage::Nothing if self.valid => {}
            _ => self.convert(f.data, f.stride, 0, 0, w, h),
        }
        self.valid = true;
    }

    /// Draws `bgrx` (a whole picture of this size, tightly packed) in.
    pub fn fill(&mut self, bgrx: &[u8]) {
        let (w, h) = (self.w, self.h);
        self.convert(bgrx, w * 4, 0, 0, w, h);
        self.valid = true;
    }

    /// BGRx → I420 for the rectangle at (`x0`, `y0`), all even.
    fn convert(&mut self, bgrx: &[u8], stride: usize, x0: usize, y0: usize, rw: usize, rh: usize) {
        let (w, cw) = (self.w, self.w / 2);
        for row in (y0..y0 + rh).step_by(2) {
            let r0 = &bgrx[row * stride + x0 * 4..row * stride + (x0 + rw) * 4];
            let r1 = &bgrx[(row + 1) * stride + x0 * 4..(row + 1) * stride + (x0 + rw) * 4];
            let (top, bottom) = self.y[row * w..(row + 2) * w].split_at_mut(w);
            let (y0r, y1r) = (&mut top[x0..x0 + rw], &mut bottom[x0..x0 + rw]);
            let c = (row / 2) * cw + x0 / 2;
            let u_row = &mut self.u[c..c + rw / 2];
            let v_row = &mut self.v[c..c + rw / 2];
            for ((((p0, p1), dy0), dy1), (du, dv)) in r0
                .chunks_exact(8)
                .zip(r1.chunks_exact(8))
                .zip(y0r.chunks_exact_mut(2))
                .zip(y1r.chunks_exact_mut(2))
                .zip(u_row.iter_mut().zip(v_row.iter_mut()))
            {
                let (b00, g00, r00) = (p0[0] as i32, p0[1] as i32, p0[2] as i32);
                let (b01, g01, r01) = (p0[4] as i32, p0[5] as i32, p0[6] as i32);
                let (b10, g10, r10) = (p1[0] as i32, p1[1] as i32, p1[2] as i32);
                let (b11, g11, r11) = (p1[4] as i32, p1[5] as i32, p1[6] as i32);
                dy0[0] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16) as u8;
                dy0[1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16) as u8;
                dy1[0] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16) as u8;
                dy1[1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16) as u8;
                let b = (b00 + b01 + b10 + b11) >> 2;
                let g = (g00 + g01 + g10 + g11) >> 2;
                let r = (r00 + r01 + r10 + r11) >> 2;
                *du = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                *dv = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        }
    }
}

pub enum Encoder {
    Gpu(gst::Encoder),
    Soft(SoftEncoder),
}

impl Encoder {
    /// The GPU's encoder when it works, else OpenH264 (`software` forces it).
    pub fn new(w: usize, h: usize, kbps: u32, fps: u32, software: bool) -> Result<Encoder> {
        if !software && std::env::var_os("GLIDE_SOFTWARE").is_none() {
            match gst::Encoder::new(w, h, kbps, fps) {
                Ok(Some(e)) => return Ok(Encoder::Gpu(e)),
                Ok(None) => {}
                Err(e) => warn!("hardware encoder: {e:#}"),
            }
        }
        Ok(Encoder::Soft(SoftEncoder::new(w, h, kbps, fps as f32)?))
    }

    pub fn name(&self) -> String {
        match self {
            Encoder::Gpu(e) => e.name(),
            Encoder::Soft(_) => "OpenH264 (software)".into(),
        }
    }

    pub fn is_hardware(&self) -> bool {
        matches!(self, Encoder::Gpu(_))
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        match self {
            Encoder::Gpu(e) => e.set_bitrate(kbps),
            Encoder::Soft(e) => e.set_bitrate(kbps),
        }
    }

    /// Annex B with the parameter sets before every keyframe, and whether
    /// it is one; None when the encoder dropped the picture.
    pub fn encode(&mut self, p: &Picture, key: bool) -> Result<Option<(Vec<u8>, bool)>> {
        match self {
            Encoder::Gpu(e) => e.encode(p, key),
            Encoder::Soft(e) => {
                if key {
                    e.force_keyframe();
                }
                let (data, k) = e.encode(&p.y, &p.u, &p.v, (p.w, p.w / 2, p.w / 2))?;
                Ok((!data.is_empty()).then_some((data, k)))
            }
        }
    }
}

/// Whether an Annex B stream holds an IDR picture.
pub fn has_idr(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if data[i + 3] & 0x1f == 5 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Logs which encoder a stream uses, once per change.
pub fn log_choice(what: &str, enc: &Encoder, w: usize, h: usize) {
    info!("{what}: encoding {w}x{h} with {}", enc.name());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::pw::MetaRegion;

    fn frame(data: &[u8], w: u32, h: u32, damage: Damage) -> Frame<'_> {
        Frame { data, stride: w as usize * 4, width: w, height: h, damage }
    }

    #[test]
    fn damage_converts_only_what_changed() {
        let (w, h) = (8u32, 4u32);
        let white = vec![255u8; (w * h * 4) as usize];
        let mut pic = Picture::new(w as usize, h as usize);
        pic.update(&frame(&white, w, h, Damage::All));
        assert!(pic.y.iter().all(|&v| v == 235));
        // A black frame, but only its top-left 2×2 block said to have changed.
        let black = vec![0u8; (w * h * 4) as usize];
        pic.update(&frame(&black, w, h, Damage::Areas(vec![MetaRegion { x: 1, y: 0, w: 1, h: 1 }])));
        assert_eq!(&pic.y[0..4], &[16, 16, 235, 235]);
        assert_eq!(&pic.y[8..12], &[16, 16, 235, 235]);
        assert_eq!(pic.y[16], 235);
        assert_eq!(pic.u[0], 128);
        // A new size starts over with the whole frame.
        let small = vec![0u8; 4 * 2 * 4];
        pic.update(&frame(&small, 4, 2, Damage::Areas(vec![MetaRegion { x: 0, y: 0, w: 1, h: 1 }])));
        assert_eq!(pic.size(), (4, 2));
        assert!(pic.y.iter().all(|&v| v == 16));
    }

    #[test]
    fn finds_idr_pictures() {
        assert!(has_idr(&[0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 0, 0, 1, 0x65, 9]));
        assert!(!has_idr(&[0, 0, 0, 1, 0x41, 1, 2]));
    }
}
