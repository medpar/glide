//! I420 to BGRx for the built-in decoder: BT.709, studio or full range, on
//! a few threads at once.

pub struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub u_stride: usize,
    pub v_stride: usize,
}

/// Fixed-point (×16384) BT.709 coefficients: luma scale and offset, then
/// Cr→R, Cb→G, Cr→G, Cb→B.
struct Coeffs {
    y: i32,
    y0: i32,
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

const STUDIO: Coeffs = Coeffs { y: 19077, y0: 16, rv: 29372, gu: 3494, gv: 8731, bu: 34610 };
const FULL: Coeffs = Coeffs { y: 16384, y0: 0, rv: 25801, gu: 3069, gv: 7669, bu: 30402 };

#[inline(always)]
fn clamp8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

fn rows(p: &Planes, w: usize, first_pair: usize, out: &mut [u8], stride: usize, c: &Coeffs) {
    let pairs = out.len() / stride / 2;
    for pair in 0..pairs {
        let row0 = (first_pair + pair) * 2;
        let uv = &p.u[(row0 / 2) * p.u_stride..];
        let vv = &p.v[(row0 / 2) * p.v_stride..];
        for dy in 0..2 {
            let yrow = &p.y[(row0 + dy) * p.y_stride..(row0 + dy) * p.y_stride + w];
            let o = &mut out[(pair * 2 + dy) * stride..(pair * 2 + dy) * stride + w * 4];
            for (x, (px, &yv)) in o.chunks_exact_mut(4).zip(yrow.iter()).enumerate() {
                let cb = uv[x / 2] as i32 - 128;
                let cr = vv[x / 2] as i32 - 128;
                let l = (yv as i32 - c.y0) * c.y + 8192;
                px[0] = clamp8((l + c.bu * cb) >> 14);
                px[1] = clamp8((l - c.gu * cb - c.gv * cr) >> 14);
                px[2] = clamp8((l + c.rv * cr) >> 14);
                px[3] = 255;
            }
        }
    }
}

/// Converts a `w`×`h` picture (even sizes) into `out`, `stride` bytes per row.
pub fn i420_to_bgrx(p: Planes, w: usize, h: usize, full_range: bool, out: &mut [u8], stride: usize) {
    let c = if full_range { &FULL } else { &STUDIO };
    let h = h & !1;
    let out = &mut out[..stride * h];
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 4);
    let pairs = h / 2;
    if threads == 1 || pairs < 64 {
        rows(&p, w, 0, out, stride, c);
        return;
    }
    let per = pairs.div_ceil(threads);
    std::thread::scope(|s| {
        for (i, chunk) in out.chunks_mut(per * 2 * stride).enumerate() {
            let p = &p;
            s.spawn(move || rows(p, w, i * per, chunk, stride, c));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(y: u8, u: u8, v: u8, full: bool) -> [u8; 4] {
        let (yp, up, vp) = (vec![y; 4], vec![u; 1], vec![v; 1]);
        let mut out = vec![0u8; 16];
        i420_to_bgrx(
            Planes { y: &yp, u: &up, v: &vp, y_stride: 2, u_stride: 1, v_stride: 1 },
            2,
            2,
            full,
            &mut out,
            8,
        );
        [out[0], out[1], out[2], out[3]]
    }

    #[test]
    fn studio_and_full_range() {
        assert_eq!(convert(235, 128, 128, false), [255, 255, 255, 255]);
        assert_eq!(convert(16, 128, 128, false), [0, 0, 0, 255]);
        assert_eq!(convert(255, 128, 128, true), [255, 255, 255, 255]);
        assert_eq!(convert(0, 128, 128, true), [0, 0, 0, 255]);
        // BT.709 studio red (Y 63, Cb 102, Cr 240).
        let [b, g, r, _] = convert(63, 102, 240, false);
        assert!(r >= 250 && g <= 4 && b <= 4, "{r} {g} {b}");
    }
}
