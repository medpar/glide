//! This Mac's screens, and the size a screen is streamed at.
//!
//! A Mac has no virtual monitor that takes the viewer's size, so the picture
//! is the screen as it is, scaled on the GPU (by ScreenCaptureKit) to fit the
//! viewer's window without changing its shape.

use glide_core::DisplayInfo;
use objc2_core_foundation::CGRect;
use objc2_core_graphics::{CGDirectDisplayID, CGDisplayMode};

/// The largest picture the encoders take: 4K, as the Mac app asks at most.
const MAX_W: u32 = 4096;
const MAX_H: u32 = 2304;
/// What the software encoder can keep up with.
const SOFT_PIXELS: u64 = 1920 * 1200;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub id: CGDirectDisplayID,
    /// Where it is in the desktop, in points (what Quartz events take).
    pub bounds: CGRect,
    /// Its pixels at its current mode.
    pub pixels: (u32, u32),
    pub refresh_hz: u32,
    pub builtin: bool,
}

impl Display {
    /// Pixels per point: 2 on a Retina screen.
    pub fn scale(&self) -> f64 {
        if self.bounds.size.width > 0.0 { self.pixels.0 as f64 / self.bounds.size.width } else { 1.0 }
    }
}

/// The active screens, the main one (with the menu bar) first.
pub fn list() -> Vec<Display> {
    let mut ids = [0 as CGDirectDisplayID; 16];
    let mut count = 0u32;
    // SAFETY: the buffer holds 16 IDs.
    let err = unsafe { objc2_core_graphics::CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != objc2_core_graphics::CGError::Success {
        return Vec::new();
    }
    let main = objc2_core_graphics::CGMainDisplayID();
    let mut ids: Vec<CGDirectDisplayID> = ids[..count as usize].to_vec();
    ids.sort_by_key(|&id| id != main);
    ids.into_iter().map(describe).collect()
}

fn describe(id: CGDirectDisplayID) -> Display {
    let bounds = objc2_core_graphics::CGDisplayBounds(id);
    let mode = objc2_core_graphics::CGDisplayCopyDisplayMode(id);
    let pixels = match &mode {
        Some(m) => (CGDisplayMode::pixel_width(Some(m)) as u32, CGDisplayMode::pixel_height(Some(m)) as u32),
        None => (bounds.size.width as u32, bounds.size.height as u32),
    };
    // Built-in panels report 0 Hz; ProMotion ones run at up to 120.
    let hz = mode.as_ref().map_or(0.0, |m| CGDisplayMode::refresh_rate(Some(m))).round() as u32;
    Display { id, bounds, pixels, refresh_hz: if hz == 0 { 60 } else { hz }, builtin: objc2_core_graphics::CGDisplayIsBuiltin(id) }
}

pub fn infos(list: &[Display]) -> Vec<DisplayInfo> {
    let mut external = 0;
    list.iter()
        .enumerate()
        .map(|(i, d)| {
            let name = if d.builtin {
                "Built-in Display".to_string()
            } else {
                external += 1;
                format!("Display {external}")
            };
            DisplayInfo {
                id: i as u32,
                name,
                x: (d.bounds.origin.x * d.scale()).round() as i32,
                y: (d.bounds.origin.y * d.scale()).round() as i32,
                width: d.pixels.0,
                height: d.pixels.1,
                refresh_hz: d.refresh_hz,
                scale_percent: (d.scale() * 100.0).round() as u32,
                primary: i == 0,
                modes: vec![d.pixels],
            }
        })
        .collect()
}

/// The size to stream a screen of `pixels` at: no larger than the screen, the
/// viewer's window (`target`) or what the encoder handles, the same shape as
/// the screen, and even.
pub fn fit(pixels: (u32, u32), target: Option<(u32, u32)>, software: bool) -> (u32, u32) {
    let (w, h) = (pixels.0.max(2) as f64, pixels.1.max(2) as f64);
    let mut scale = (MAX_W as f64 / w).min(MAX_H as f64 / h).min(1.0);
    if let Some((tw, th)) = target
        && tw >= 2
        && th >= 2
    {
        scale = scale.min(tw as f64 / w).min(th as f64 / h);
    }
    if software {
        scale = scale.min((SOFT_PIXELS as f64 / (w * h)).sqrt());
    }
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(w * scale), even(h * scale))
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn fits_the_window_without_changing_shape() {
        // A Retina MacBook Air shown in a 1440×900 window.
        assert_eq!(fit((2940, 1912), Some((1440, 900)), false), (1384, 900));
        // Never larger than the screen itself.
        assert_eq!(fit((1920, 1080), Some((3840, 2160)), false), (1920, 1080));
        // The screen's own size when the viewer asks for none.
        assert_eq!(fit((2560, 1440), None, false), (2560, 1440));
    }

    #[test]
    fn stays_within_encoder_limits() {
        assert_eq!(fit((6016, 3384), None, false), (4096, 2304));
        let (w, h) = fit((3024, 1964), None, true);
        assert!(w as u64 * h as u64 <= 1920 * 1200 && w % 2 == 0 && h % 2 == 0);
    }

    #[test]
    fn sizes_are_even() {
        let (w, h) = fit((1366, 769), Some((1001, 1001)), false);
        assert_eq!((w % 2, h % 2), (0, 0));
    }
}
