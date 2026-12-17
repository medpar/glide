//! Clipboard pictures. Glide carries them as PNG, but most Windows apps
//! (Word among them) paste a bitmap (CF_DIB), and Print Screen offers nothing
//! else. These convert between the two, as the Windows host's do
//! (glide-host's clipimage.rs, kept apart so the host stays untouched).

use std::io::Cursor;

/// The largest picture converted either way, in pixels (8K is 33 MP).
const MAX_PIXELS: usize = 64 << 20;

/// Both bitmap clipboard representations decoded in one pass from PNG:
/// - `dib`: 40-byte `BITMAPINFOHEADER` (`CF_DIB`), bottom-up 32-bit `BI_RGB`
///   BGRX laid on white for apps that ignore alpha.
/// - `dibv5`: 124-byte `BITMAPV5HEADER` (`CF_DIBV5`), bottom-up 32-bit
///   `BI_BITFIELDS` BGRA with straight alpha and `LCS_sRGB` for Office/modern apps.
pub struct DibPair {
    pub dib: Vec<u8>,
    pub dibv5: Vec<u8>,
}

/// Decodes a PNG once into both `CF_DIB` and `CF_DIBV5` clipboard buffers.
pub fn png_to_dibs(png: &[u8]) -> Option<DibPair> {
    let limits = png::Limits { bytes: MAX_PIXELS * 4 + (1 << 20) };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png), limits);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    // Keep the picture's density so it pastes at the size it had on the Mac.
    let density = reader.info().pixel_dims.filter(|d| d.unit == png::Unit::Meter).map_or((0, 0), |d| (d.xppu, d.yppu));
    let mut buf = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 || w.checked_mul(h)? > MAX_PIXELS || frame.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let n = match frame.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return None,
    };
    let mut dib = Vec::with_capacity(40 + w * h * 4);
    let mut dibv5 = Vec::with_capacity(124 + w * h * 4);
    dib.extend_from_slice(&info_header(w, h, density));
    dibv5.extend_from_slice(&v5_header(w, h, density));
    for y in (0..h).rev() {
        let row = buf.get(y * frame.line_size..)?.get(..w * n)?;
        for p in row.chunks_exact(n) {
            let (r, g, b, a) = match n {
                1 => (p[0], p[0], p[0], 255),
                2 => (p[0], p[0], p[0], p[1]),
                3 => (p[0], p[1], p[2], 255),
                _ => (p[0], p[1], p[2], p[3]),
            };
            dibv5.extend_from_slice(&[b, g, r, a]);
            if a == 255 {
                dib.extend_from_slice(&[b, g, r, 255]);
            } else {
                let aa = a as u32;
                let inv = 255 - aa;
                let on_white = |c: u8| ((c as u32 * aa + 255 * inv + 127) / 255) as u8;
                dib.extend_from_slice(&[on_white(b), on_white(g), on_white(r), 255]);
            }
        }
    }
    Some(DibPair { dib, dibv5 })
}

/// A PNG as a packed CF_DIB: a BITMAPINFOHEADER, then bottom-up 32-bit BGRX
/// rows. Transparent parts are laid on white, since most apps ignore alpha in
/// a DIB; apps that read the PNG or CF_DIBV5 keep it.
#[cfg(test)]
pub fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    png_to_dibs(png).map(|p| p.dib)
}

/// A packed CF_DIB (24- or 32-bit, any header version) as PNG.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let u32_at = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let header = u32_at(0)? as usize;
    let (w, h) = (u32_at(4)? as i32, u32_at(8)? as i32);
    let bits = u32_at(12)? >> 16;
    let compression = u32_at(16)?;
    let colors = u32_at(32)? as usize;
    let density = (u32_at(24)? as i32, u32_at(28)? as i32);
    if header < 40 || w <= 0 || h == 0 || colors > 256 {
        return None;
    }
    let (w, h, top_down) = (w as usize, h.unsigned_abs() as usize, h < 0);
    if w.checked_mul(h)? > MAX_PIXELS {
        return None;
    }
    // Channel masks: BI_RGB is BGR(X); BI_BITFIELDS gives them at offset 40,
    // after a 40-byte header or inside a larger one.
    let (masks, after) = match (compression, bits) {
        (0, 24 | 32) => ([0xFF_0000, 0xFF00, 0xFF, 0xFF00_0000], 0),
        (3, 32) => {
            let alpha = if header >= 56 { u32_at(52)? } else { 0 };
            ([u32_at(40)?, u32_at(44)?, u32_at(48)?, alpha], if header == 40 { 12 } else { 0 })
        }
        _ => return None,
    };
    // Each channel is one byte wide; alpha may be missing.
    let shift = |m: u32| (m != 0 && (m >> m.trailing_zeros()) == 0xFF).then(|| m.trailing_zeros());
    let (rs, gs, bs) = (shift(masks[0])?, shift(masks[1])?, shift(masks[2])?);
    let alpha_shift = shift(masks[3]);
    let start = header + after + colors * 4;
    let stride = (w * bits as usize / 8 + 3) & !3;
    let pixels = dib.get(start..start.checked_add(stride.checked_mul(h)?)?)?;

    let mut rgba = Vec::with_capacity(w * h * 4);
    let mut any_alpha = false;
    for y in 0..h {
        let row = if top_down { y } else { h - 1 - y };
        let line = &pixels[row * stride..row * stride + w * bits as usize / 8];
        if bits == 24 {
            for p in line.chunks_exact(3) {
                rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
            }
        } else {
            for p in line.chunks_exact(4) {
                let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                let a = alpha_shift.map_or(255, |s| (v >> s) as u8);
                any_alpha |= a != 0;
                rgba.extend_from_slice(&[(v >> rs) as u8, (v >> gs) as u8, (v >> bs) as u8, a]);
            }
        }
    }
    // Many apps leave the fourth byte at zero: that's an opaque picture.
    if bits == 32 && !any_alpha {
        rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    let density = (density.0.max(0) as u32, density.1.max(0) as u32);
    encode_png(w, h, &rgba, density)
}

fn info_header(w: usize, h: usize, density: (u32, u32)) -> [u8; 40] {
    let mut b = [0u8; 40];
    let fields: [(usize, &[u8]); 8] = [
        (0, &40u32.to_le_bytes()),
        (4, &(w as i32).to_le_bytes()),
        // Positive height: bottom-up rows, which every app reads.
        (8, &(h as i32).to_le_bytes()),
        (12, &1u16.to_le_bytes()),
        (14, &32u16.to_le_bytes()),
        (20, &((w * h * 4) as u32).to_le_bytes()),
        (24, &(density.0 as i32).to_le_bytes()),
        (28, &(density.1 as i32).to_le_bytes()),
    ];
    for (at, v) in fields {
        b[at..at + v.len()].copy_from_slice(v);
    }
    b
}

fn v5_header(w: usize, h: usize, density: (u32, u32)) -> [u8; 124] {
    let mut b = [0u8; 124];
    b[..40].copy_from_slice(&info_header(w, h, density));
    // bV5Size = 124, bV5Compression = BI_BITFIELDS (3), RGBA masks, LCS_sRGB.
    let fields: [(usize, u32); 7] = [
        (0, 124),
        (16, 3),
        (40, 0x00FF_0000), // red
        (44, 0x0000_FF00), // green
        (48, 0x0000_00FF), // blue
        (52, 0xFF00_0000), // alpha
        (56, 0x7352_4742), // LCS_sRGB ('sRGB')
    ];
    for (at, v) in fields {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    b
}

/// RGBA pixels as PNG; RGB when nothing is transparent.
fn encode_png(w: usize, h: usize, rgba: &[u8], density: (u32, u32)) -> Option<Vec<u8>> {
    let opaque = rgba.chunks_exact(4).all(|p| p[3] == 255);
    let rgb: Vec<u8>;
    let data = if opaque {
        rgb = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        &rgb[..]
    } else {
        rgba
    };
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w as u32, h as u32);
    encoder.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    if density.0 > 0 && density.1 > 0 {
        encoder.set_pixel_dims(Some(png::PixelDimensions { xppu: density.0, yppu: density.1, unit: png::Unit::Meter }));
    }
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(data).ok()?;
    writer.finish().ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 144 dpi, as on a Retina Mac.
    const RETINA: (u32, u32) = (5669, 5669);

    fn decode(png: &[u8]) -> (u32, u32, png::ColorType, Vec<u8>, Option<png::PixelDimensions>) {
        let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
        let dims = reader.info().pixel_dims;
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let f = reader.next_frame(&mut buf).unwrap();
        buf.truncate(f.line_size * f.height as usize);
        (f.width, f.height, f.color_type, buf, dims)
    }

    fn le32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    // Top row: red, transparent, half-transparent blue. Bottom row: green, white, black.
    fn sample() -> Vec<u8> {
        let rgba = [255, 0, 0, 255, 9, 9, 9, 0, 0, 0, 255, 128, 0, 255, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255];
        encode_png(3, 2, &rgba, RETINA).unwrap()
    }

    #[test]
    fn png_becomes_a_bottom_up_dib_on_white() {
        let dib = png_to_dib(&sample()).unwrap();
        assert_eq!(dib.len(), 40 + 3 * 2 * 4);
        assert_eq!(le32(&dib, 0), 40);
        assert_eq!((le32(&dib, 4), le32(&dib, 8)), (3, 2));
        assert_eq!(le32(&dib, 12), 1 | 32 << 16); // planes, bits
        assert_eq!(le32(&dib, 16), 0); // BI_RGB
        assert_eq!((le32(&dib, 24), le32(&dib, 28)), RETINA);
        let px = &dib[40..];
        // First row in memory is the picture's bottom row (BGRX).
        assert_eq!(&px[0..12], &[0, 255, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255]);
        assert_eq!(&px[12..16], &[0, 0, 255, 255]); // red
        assert_eq!(&px[16..20], &[255, 255, 255, 255]); // transparent: white
        assert_eq!(&px[20..24], &[255, 127, 127, 255]); // blue at half: on white
    }

    #[test]
    fn dib_round_trips_to_an_opaque_png() {
        let png = dib_to_png(&png_to_dib(&sample()).unwrap()).unwrap();
        let (w, h, color, px, dims) = decode(&png);
        assert_eq!((w, h, color), (3, 2, png::ColorType::Rgb));
        assert_eq!(px, [255, 0, 0, 255, 255, 255, 127, 127, 255, 0, 255, 0, 255, 255, 255, 0, 0, 0]);
        let dims = dims.unwrap();
        assert_eq!((dims.xppu, dims.yppu, dims.unit), (RETINA.0, RETINA.1, png::Unit::Meter));
    }

    #[test]
    fn grayscale_and_palette_pngs_convert() {
        let mut gray = Vec::new();
        let mut e = png::Encoder::new(&mut gray, 2, 1);
        e.set_color(png::ColorType::Grayscale);
        e.set_depth(png::BitDepth::Eight);
        e.write_header().unwrap().write_image_data(&[0, 200]).unwrap();
        let dib = png_to_dib(&gray).unwrap();
        assert_eq!(&dib[40..], &[0, 0, 0, 255, 200, 200, 200, 255]);

        let mut indexed = Vec::new();
        let mut e = png::Encoder::new(&mut indexed, 2, 1);
        e.set_color(png::ColorType::Indexed);
        e.set_depth(png::BitDepth::Eight);
        e.set_palette(vec![10, 20, 30, 40, 50, 60]);
        e.write_header().unwrap().write_image_data(&[1, 0]).unwrap();
        let dib = png_to_dib(&indexed).unwrap();
        assert_eq!(&dib[40..], &[60, 50, 40, 255, 30, 20, 10, 255]);
    }

    #[test]
    fn top_down_24_bit_dib_with_row_padding() {
        // 3 × 2, rows of 9 bytes padded to 12; first row is the top one.
        let mut dib = info_header(3, 2, (0, 0)).to_vec();
        dib[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]); // red green blue
        dib.extend_from_slice(&[0, 0, 0, 255, 255, 255, 128, 128, 128, 0, 0, 0]); // black white gray
        let (w, h, color, px, dims) = decode(&dib_to_png(&dib).unwrap());
        assert_eq!((w, h, color), (3, 2, png::ColorType::Rgb));
        assert!(dims.is_none());
        assert_eq!(px, [255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 128, 128, 128]);
    }

    #[test]
    fn bitfields_dibs_keep_alpha() {
        // BITMAPV5HEADER with an alpha mask; one opaque and one half-transparent pixel.
        let mut v5 = vec![0u8; 124];
        v5[0..4].copy_from_slice(&124u32.to_le_bytes());
        v5[4..8].copy_from_slice(&2i32.to_le_bytes());
        v5[8..12].copy_from_slice(&1i32.to_le_bytes());
        v5[12..16].copy_from_slice(&(1u32 | 32 << 16).to_le_bytes());
        v5[16..20].copy_from_slice(&3u32.to_le_bytes());
        for (at, m) in [(40, 0xFF_0000u32), (44, 0xFF00), (48, 0xFF), (52, 0xFF00_0000)] {
            v5[at..at + 4].copy_from_slice(&m.to_le_bytes());
        }
        v5.extend_from_slice(&[30, 20, 10, 255, 0, 0, 200, 128]);
        let (_, _, color, px, _) = decode(&dib_to_png(&v5).unwrap());
        assert_eq!(color, png::ColorType::Rgba);
        assert_eq!(px, [10, 20, 30, 255, 200, 0, 0, 128]);

        // A 40-byte header with its three masks after it, and no alpha.
        let mut dib = info_header(1, 1, (0, 0)).to_vec();
        dib[16..20].copy_from_slice(&3u32.to_le_bytes());
        for m in [0xFFu32, 0xFF00, 0xFF_0000] {
            dib.extend_from_slice(&m.to_le_bytes()); // R G B masks: RGBX order
        }
        dib.extend_from_slice(&[1, 2, 3, 0]);
        let (_, _, color, px, _) = decode(&dib_to_png(&dib).unwrap());
        assert_eq!((color, px), (png::ColorType::Rgb, vec![1, 2, 3]));
    }

    #[test]
    fn zero_fourth_byte_means_opaque() {
        let mut dib = info_header(2, 1, (0, 0)).to_vec();
        dib.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
        let (_, _, color, px, _) = decode(&dib_to_png(&dib).unwrap());
        assert_eq!((color, px), (png::ColorType::Rgb, vec![3, 2, 1, 6, 5, 4]));
    }

    #[test]
    fn png_becomes_a_dibv5_keeping_alpha_and_density() {
        let pair = png_to_dibs(&sample()).unwrap();
        let v5 = &pair.dibv5;
        assert_eq!(v5.len(), 124 + 3 * 2 * 4);
        assert_eq!(le32(v5, 0), 124);
        assert_eq!((le32(v5, 4), le32(v5, 8)), (3, 2));
        assert_eq!(le32(v5, 16), 3); // BI_BITFIELDS
        assert_eq!((le32(v5, 24), le32(v5, 28)), RETINA);
        assert_eq!(le32(v5, 52), 0xFF00_0000);
        assert_eq!(le32(v5, 56), 0x7352_4742); // LCS_sRGB
        // Round-trip through dib_to_png preserves transparency and density.
        let png = dib_to_png(v5).unwrap();
        let (w, h, color, px, dims) = decode(&png);
        assert_eq!((w, h, color), (3, 2, png::ColorType::Rgba));
        assert_eq!(&px[4..8], &[9, 9, 9, 0]);
        assert_eq!(&px[8..12], &[0, 0, 255, 128]);
        let dims = dims.unwrap();
        assert_eq!((dims.xppu, dims.yppu), RETINA);
    }

    #[test]
    fn bad_input_is_refused() {
        assert!(png_to_dib(b"not a png").is_none());
        assert!(dib_to_png(&[]).is_none());
        let mut short = png_to_dib(&sample()).unwrap();
        short.truncate(50);
        assert!(dib_to_png(&short).is_none());
        let mut paletted = info_header(1, 1, (0, 0)).to_vec();
        paletted[14..16].copy_from_slice(&8u16.to_le_bytes());
        assert!(dib_to_png(&paletted).is_none());
        let mut huge = info_header(1, 1, (0, 0)).to_vec();
        huge[4..8].copy_from_slice(&100_000i32.to_le_bytes());
        huge[8..12].copy_from_slice(&100_000i32.to_le_bytes());
        assert!(dib_to_png(&huge).is_none());
    }
}
