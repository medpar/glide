//! A picture with a short message, sent while there's no screen to show
//! (the desktop is starting, locked or unsupported), so the viewer is never
//! left with nothing.

use super::encode::Picture;

/// A `w`×`h` dark picture with `text` in the middle.
pub fn picture(w: u32, h: u32, text: &str) -> Picture {
    let (w, h) = ((w.max(64) & !1) as usize, (h.max(64) & !1) as usize);
    let mut bgrx = vec![0u8; w * h * 4];
    for px in bgrx.chunks_exact_mut(4) {
        px.copy_from_slice(&[0x30, 0x2a, 0x26, 0xff]);
    }
    let lines = wrap(&text.to_uppercase(), 40);
    // Each glyph is 5×7 dots on a 6×9 grid; the text takes about half the width.
    let longest = lines.iter().map(|l| l.chars().count()).max().unwrap_or(1).max(1);
    let dot = ((w / 2) / (longest * 6)).clamp(2, 8);
    let line_h = 9 * dot;
    let top = h.saturating_sub(lines.len() * line_h) / 2;
    for (i, line) in lines.iter().enumerate() {
        let n = line.chars().count();
        let left = w.saturating_sub(n * 6 * dot) / 2;
        for (j, c) in line.chars().enumerate() {
            let cols = glyph(c);
            for (cx, col) in cols.iter().enumerate() {
                for cy in 0..7 {
                    if col >> cy & 1 == 0 {
                        continue;
                    }
                    let (x0, y0) = (left + (j * 6 + cx) * dot, top + i * line_h + cy * dot);
                    for y in y0..(y0 + dot).min(h) {
                        for x in x0..(x0 + dot).min(w) {
                            bgrx[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[0xe8, 0xe8, 0xe8, 0xff]);
                        }
                    }
                }
            }
        }
    }
    let mut pic = Picture::new(w, h);
    pic.fill(&bgrx);
    pic
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let last = lines.last_mut().unwrap();
        if !last.is_empty() && last.chars().count() + 1 + word.chars().count() > width {
            lines.push(word.to_string());
        } else {
            if !last.is_empty() {
                last.push(' ');
            }
            last.push_str(word);
        }
    }
    lines
}

/// 5×7 dots, one byte per column, top row in bit 0.
fn glyph(c: char) -> [u8; 5] {
    match c {
        '0' => [0x3E, 0x51, 0x49, 0x45, 0x3E],
        '1' => [0x00, 0x42, 0x7F, 0x40, 0x00],
        '2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        '3' => [0x21, 0x41, 0x45, 0x4B, 0x31],
        '4' => [0x18, 0x14, 0x12, 0x7F, 0x10],
        '5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        '6' => [0x3C, 0x4A, 0x49, 0x49, 0x30],
        '7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        '8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        '9' => [0x06, 0x49, 0x49, 0x29, 0x1E],
        'A' => [0x7E, 0x11, 0x11, 0x11, 0x7E],
        'B' => [0x7F, 0x49, 0x49, 0x49, 0x36],
        'C' => [0x3E, 0x41, 0x41, 0x41, 0x22],
        'D' => [0x7F, 0x41, 0x41, 0x22, 0x1C],
        'E' => [0x7F, 0x49, 0x49, 0x49, 0x41],
        'F' => [0x7F, 0x09, 0x09, 0x09, 0x01],
        'G' => [0x3E, 0x41, 0x49, 0x49, 0x7A],
        'H' => [0x7F, 0x08, 0x08, 0x08, 0x7F],
        'I' => [0x00, 0x41, 0x7F, 0x41, 0x00],
        'J' => [0x20, 0x40, 0x41, 0x3F, 0x01],
        'K' => [0x7F, 0x08, 0x14, 0x22, 0x41],
        'L' => [0x7F, 0x40, 0x40, 0x40, 0x40],
        'M' => [0x7F, 0x02, 0x0C, 0x02, 0x7F],
        'N' => [0x7F, 0x04, 0x08, 0x10, 0x7F],
        'O' => [0x3E, 0x41, 0x41, 0x41, 0x3E],
        'P' => [0x7F, 0x09, 0x09, 0x09, 0x06],
        'Q' => [0x3E, 0x41, 0x51, 0x21, 0x5E],
        'R' => [0x7F, 0x09, 0x19, 0x29, 0x46],
        'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        'T' => [0x01, 0x01, 0x7F, 0x01, 0x01],
        'U' => [0x3F, 0x40, 0x40, 0x40, 0x3F],
        'V' => [0x1F, 0x20, 0x40, 0x20, 0x1F],
        'W' => [0x3F, 0x40, 0x38, 0x40, 0x3F],
        'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        '.' | '…' => [0x00, 0x60, 0x60, 0x00, 0x00],
        ',' => [0x00, 0x50, 0x30, 0x00, 0x00],
        '\'' | '’' => [0x00, 0x00, 0x03, 0x00, 0x00],
        ':' => [0x00, 0x36, 0x36, 0x00, 0x00],
        '-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        '/' => [0x20, 0x10, 0x08, 0x04, 0x02],
        _ => [0; 5],
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn draws_text() {
        let pic = super::picture(640, 360, "Glide needs GNOME on Wayland.");
        assert_eq!(pic.size(), (640, 360));
        assert!(pic.is_valid());
        // Light dots on the dark background.
        assert!(pic.y.iter().any(|&v| v > 200));
        assert!(pic.y.iter().filter(|&&v| v < 60).count() > pic.y.len() / 2);
    }
}
