//! DXGI pointer shapes to straight RGBA.

use glide_core::CursorShape;
use windows::Win32::Graphics::Dxgi::{
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};

pub fn convert(buf: &[u8], si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO) -> Option<CursorShape> {
    let w = si.Width as usize;
    let pitch = si.Pitch as usize;
    let kind = si.Type as i32;
    let (h, mut rgba) = if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
        let h = si.Height as usize / 2;
        let mut out = vec![0u8; w * h * 4];
        let mut invert = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let byte = x / 8;
                let bit = 0x80 >> (x % 8);
                let and = buf.get(y * pitch + byte)? & bit != 0;
                let xor = buf.get((y + h) * pitch + byte)? & bit != 0;
                let i = (y * w + x) * 4;
                match (and, xor) {
                    (false, false) => out[i..i + 4].copy_from_slice(&[0, 0, 0, 255]),
                    (false, true) => out[i..i + 4].copy_from_slice(&[255, 255, 255, 255]),
                    (true, false) => {}
                    (true, true) => invert[y * w + x] = true,
                }
            }
        }
        outline_inverted(&mut out, &invert, w, h);
        (h, out)
    } else if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 || kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 {
        let h = si.Height as usize;
        let masked = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0;
        let mut out = vec![0u8; w * h * 4];
        let mut invert = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let s = y * pitch + x * 4;
                let px = buf.get(s..s + 4)?;
                let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
                let i = (y * w + x) * 4;
                if masked {
                    if a == 0 {
                        out[i..i + 4].copy_from_slice(&[r, g, b, 255]);
                    } else if r | g | b != 0 {
                        invert[y * w + x] = true;
                    }
                } else {
                    out[i..i + 4].copy_from_slice(&[r, g, b, a]);
                }
            }
        }
        if masked {
            outline_inverted(&mut out, &invert, w, h);
        }
        (h, out)
    } else {
        return None;
    };
    if w == 0 || h == 0 {
        return None;
    }
    rgba.truncate(w * h * 4);
    Some(CursorShape {
        width: w as u16,
        height: h as u16,
        hot_x: si.HotSpot.x.max(0) as u16,
        hot_y: si.HotSpot.y.max(0) as u16,
        rgba,
    })
}

/// "Invert screen" pixels can't be reproduced locally: draw them black with a
/// white halo so they stay visible on any background (like the macOS I-beam).
fn outline_inverted(out: &mut [u8], invert: &[bool], w: usize, h: usize) {
    for y in 0..h {
        for x in 0..w {
            if !invert[y * w + x] {
                continue;
            }
            for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                let nx = x as i32 + dx;
                let ny = y as i32 + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let j = ny as usize * w + nx as usize;
                if !invert[j] && out[j * 4 + 3] == 0 {
                    out[j * 4..j * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            if invert[y * w + x] {
                let i = (y * w + x) * 4;
                out[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
}

pub fn shape_id(s: &CursorShape) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in [s.width.to_le_bytes(), s.height.to_le_bytes(), s.hot_x.to_le_bytes(), s.hot_y.to_le_bytes()].concat().iter().chain(&s.rgba) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
