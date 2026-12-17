//! The PC's pointer shapes as Windows cursors, shown over the picture at the
//! size the picture is drawn, as the Mac app does. The app shows the handle
//! from EV_CURSOR; every handle stays valid until the session closes.

use std::collections::{HashMap, VecDeque};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Shapes kept to show again by id (the PC sends each one once).
const SHAPES: usize = 64;
/// Cursors made; older ones, long out of use, are destroyed.
const MADE: usize = 256;

struct Shape {
    rgba: Vec<u8>,
    w: u32,
    h: u32,
    hot: (u32, u32),
}

#[derive(Default)]
pub struct Cursors {
    shapes: HashMap<u64, Shape>,
    /// (id, scale in percent, cursor), oldest first.
    made: VecDeque<(u64, u32, isize)>,
    blank: Option<isize>,
    shown: Option<isize>,
}

impl Cursors {
    /// The PC's pointer changed (`rgba` is straight RGBA8, or None for a
    /// shape it sent before); `scale` is window pixels per picture pixel.
    /// The cursor to show, when it differs from the one shown.
    #[allow(clippy::too_many_arguments)]
    pub fn update(&mut self, id: u64, visible: bool, rgba: Option<&[u8]>, w: u32, h: u32, hot_x: u32, hot_y: u32, scale: f64) -> Option<isize> {
        if let Some(rgba) = rgba.filter(|r| w > 0 && h > 0 && r.len() == (w * h * 4) as usize) {
            if self.shapes.len() >= SHAPES {
                self.shapes.clear();
            }
            self.shapes.insert(id, Shape { rgba: rgba.to_vec(), w, h, hot: (hot_x, hot_y) });
        }
        let cursor = if visible { self.cursor(id, scale) } else { self.blank() };
        let cursor = cursor.unwrap_or_else(|| unsafe { LoadCursorW(None, IDC_ARROW) }.map_or(0, |c| c.0 as isize));
        (self.shown != Some(cursor)).then(|| {
            self.shown = Some(cursor);
            cursor
        })
    }

    fn cursor(&mut self, id: u64, scale: f64) -> Option<isize> {
        let shape = self.shapes.get(&id)?;
        // Within a percent of the picture's own size, draw it as is.
        let scale = if (scale - 1.0).abs() < 0.01 { 1.0 } else { scale.clamp(0.25, 4.0) };
        let percent = (scale * 100.0).round() as u32;
        if let Some(&(_, _, c)) = self.made.iter().find(|m| m.0 == id && m.1 == percent) {
            return Some(c);
        }
        let c = if percent == 100 {
            make(&shape.rgba, shape.w, shape.h, shape.hot)?
        } else {
            let (w, h) = (((shape.w as f64 * scale).round() as u32).clamp(1, 256), ((shape.h as f64 * scale).round() as u32).clamp(1, 256));
            let rgba = resample(&shape.rgba, shape.w, shape.h, w, h);
            let hot = ((shape.hot.0 as f64 * scale) as u32, (shape.hot.1 as f64 * scale) as u32);
            make(&rgba, w, h, hot)?
        };
        if self.made.len() >= MADE
            && let Some((_, _, old)) = self.made.pop_front()
        {
            unsafe {
                let _ = DestroyCursor(HCURSOR(old as _));
            }
        }
        self.made.push_back((id, percent, c));
        Some(c)
    }

    /// Shown while the PC hides its pointer (as when typing).
    fn blank(&mut self) -> Option<isize> {
        if self.blank.is_none() {
            self.blank = make(&[0; 32 * 32 * 4], 32, 32, (0, 0));
        }
        self.blank
    }
}

impl Drop for Cursors {
    fn drop(&mut self) {
        for c in self.made.iter().map(|m| m.2).chain(self.blank) {
            unsafe {
                let _ = DestroyCursor(HCURSOR(c as _));
            }
        }
    }
}

/// Bilinear scaling with premultiplied alpha, so edges don't darken.
fn resample(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let px = |x: i64, y: i64| -> [f32; 4] {
        let (x, y) = (x.clamp(0, sw as i64 - 1) as usize, y.clamp(0, sh as i64 - 1) as usize);
        let p = &src[(y * sw as usize + x) * 4..][..4];
        let a = p[3] as f32 / 255.0;
        [p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, p[3] as f32]
    };
    let mut out = Vec::with_capacity((dw * dh * 4) as usize);
    for y in 0..dh {
        let fy = (y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5;
        let (y0, ty) = (fy.floor() as i64, fy - fy.floor());
        for x in 0..dw {
            let fx = (x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5;
            let (x0, tx) = (fx.floor() as i64, fx - fx.floor());
            let (a, b, c, d) = (px(x0, y0), px(x0 + 1, y0), px(x0, y0 + 1), px(x0 + 1, y0 + 1));
            let mix = |i: usize| (a[i] * (1.0 - tx) + b[i] * tx) * (1.0 - ty) + (c[i] * (1.0 - tx) + d[i] * tx) * ty;
            let alpha = mix(3);
            let un = |v: f32| if alpha > 0.0 { (v * 255.0 / alpha).round().clamp(0.0, 255.0) as u8 } else { 0 };
            out.extend_from_slice(&[un(mix(0)), un(mix(1)), un(mix(2)), alpha.round().clamp(0.0, 255.0) as u8]);
        }
    }
    out
}

/// A cursor from straight RGBA8: a 32-bit BGRA colour bitmap, whose alpha
/// Windows uses, and an empty mask.
fn make(rgba: &[u8], w: u32, h: u32, hot: (u32, u32)) -> Option<isize> {
    let header = BITMAPV5HEADER {
        bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: w as i32,
        bV5Height: -(h as i32),
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let dc = GetDC(None);
        let color = CreateDIBSection(Some(dc), &header as *const _ as *const BITMAPINFO, DIB_RGB_COLORS, &mut bits, None, 0);
        ReleaseDC(None, dc);
        let color = color.ok()?;
        let out = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (o, i) in out.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
            o.copy_from_slice(&[i[2], i[1], i[0], i[3]]);
        }
        // Rows of a 1-bit bitmap are padded to 16 bits.
        let mask_bits = vec![0u8; (w as usize).div_ceil(16) * 2 * h as usize];
        let mask = CreateBitmap(w as i32, h as i32, 1, 1, Some(mask_bits.as_ptr() as *const _));
        let info = ICONINFO { fIcon: false.into(), xHotspot: hot.0, yHotspot: hot.1, hbmMask: mask, hbmColor: color };
        let cursor = CreateIconIndirect(&info);
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        cursor.ok().map(|c| c.0 as isize)
    }
}
