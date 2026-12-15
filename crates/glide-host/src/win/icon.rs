//! The Glide mark rasterized at runtime (tray and window icons).

/// RGBA pixels of the mark at `size`x`size`. `live` adds the in-session dot.
pub fn render(size: u32, live: bool) -> (Vec<u8>, u32) {
    let n = size as usize;
    let mut out = vec![0u8; n * n * 4];
    const SS: usize = 4;
    let accent = [0x1f, 0x6f, 0xeb];
    let dot = [0x2e, 0xb8, 0x5c];
    for y in 0..n {
        for x in 0..n {
            let (mut bg, mut fg, mut dt) = (0u32, 0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let u = (x as f32 + (sx as f32 + 0.5) / SS as f32) / n as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / SS as f32) / n as f32;
                    if rounded_rect(u, v, 0.04, 0.22) {
                        bg += 1;
                        if chevron(u, v) {
                            fg += 1;
                        }
                    }
                    if live && ((u - 0.8).powi(2) + (v - 0.8).powi(2)).sqrt() < 0.17 {
                        dt += 1;
                    }
                }
            }
            let total = (SS * SS) as f32;
            let (a_bg, a_fg, a_dt) = (bg as f32 / total, fg as f32 / total, dt as f32 / total);
            let mut c = [accent[0] as f32, accent[1] as f32, accent[2] as f32];
            if a_bg > 0.0 {
                let k = a_fg / a_bg;
                for i in 0..3 {
                    c[i] = c[i] * (1.0 - k) + 255.0 * k;
                }
            }
            let mut a = a_bg;
            if a_dt > 0.0 {
                for i in 0..3 {
                    c[i] = c[i] * (1.0 - a_dt) + dot[i] as f32 * a_dt;
                }
                a = a.max(a_dt);
            }
            let i = (y * n + x) * 4;
            out[i] = c[0] as u8;
            out[i + 1] = c[1] as u8;
            out[i + 2] = c[2] as u8;
            out[i + 3] = (a * 255.0) as u8;
        }
    }
    (out, size)
}

fn rounded_rect(u: f32, v: f32, inset: f32, r: f32) -> bool {
    let (lo, hi) = (inset, 1.0 - inset);
    if u < lo || u > hi || v < lo || v > hi {
        return false;
    }
    let cx = u.clamp(lo + r, hi - r);
    let cy = v.clamp(lo + r, hi - r);
    (u - cx).powi(2) + (v - cy).powi(2) <= r * r
}

fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    ((px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2)).sqrt()
}

fn chevron(u: f32, v: f32) -> bool {
    let w = 0.065;
    seg_dist(u, v, 0.40, 0.28, 0.62, 0.50) < w || seg_dist(u, v, 0.62, 0.50, 0.40, 0.72) < w
}
