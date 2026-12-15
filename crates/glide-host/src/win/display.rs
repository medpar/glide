//! Display modes, DPI and temporary resolution changes.

use std::collections::HashMap;
use std::sync::Mutex;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::core::PCWSTR;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn current_mode(device: &str) -> Option<DEVMODEW> {
    let name = wide(device);
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool().then_some(dm) }
}

/// (current refresh rate, distinct resolutions largest first)
pub fn modes(device: &str) -> (u32, Vec<(u32, u32)>) {
    let name = wide(device);
    let refresh = current_mode(device).map(|m| m.dmDisplayFrequency).unwrap_or(60);
    let mut list: Vec<(u32, u32)> = Vec::new();
    let mut i = 0;
    loop {
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if !unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm) }.as_bool() {
            break;
        }
        i += 1;
        if dm.dmBitsPerPel < 24 || dm.dmPelsWidth < 800 {
            continue;
        }
        let m = (dm.dmPelsWidth, dm.dmPelsHeight);
        if !list.contains(&m) {
            list.push(m);
        }
    }
    list.sort_by(|a, b| (b.0 * b.1).cmp(&(a.0 * a.1)));
    (refresh, list)
}

pub fn scale_percent(monitor: HMONITOR) -> u32 {
    let (mut x, mut y) = (96u32, 96u32);
    unsafe {
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
    }
    x * 100 / 96
}

static ORIGINAL: Mutex<Option<HashMap<String, (u32, u32)>>> = Mutex::new(None);

/// Fit the PC's own screen to a `w`×`h` window (not persisted): the exact
/// mode if the screen has it, else the largest one of the same shape that fits.
/// A mode of another shape would only trade the bars for a blurrier picture,
/// so then the screen is left as it is.
pub fn set_resolution(device: &str, w: u32, h: u32) -> bool {
    let Some(cur) = current_mode(device) else { return false };
    let (_, list) = modes(device);
    let shape = |(mw, mh): (u32, u32)| (mw as f64 / mh as f64 - w as f64 / h as f64).abs() < 0.02;
    let best = list
        .iter()
        .copied()
        .filter(|&m| shape(m) && m.0 <= w && m.1 <= h)
        .max_by_key(|m| m.0 * m.1);
    let Some((bw, bh)) = best else { return false };
    if (bw, bh) == (cur.dmPelsWidth, cur.dmPelsHeight) {
        return true;
    }
    // Don't drop far below the screen's own size just to match the shape.
    if (bw * bh) as f64 <= 0.6 * (cur.dmPelsWidth * cur.dmPelsHeight) as f64 && (bw, bh) != (w, h) {
        return false;
    }
    ORIGINAL
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .entry(device.to_string())
        .or_insert((cur.dmPelsWidth, cur.dmPelsHeight));
    apply(device, bw, bh)
}

/// The screen's current refresh rate.
pub fn current_hz(device: &str) -> Option<u32> {
    current_mode(device).map(|m| m.dmDisplayFrequency)
}

/// Exactly `w`×`h` at `hz` (the virtual display offers any size we list, at
/// 60 and 120 Hz).
pub fn set_exact(device: &str, w: u32, h: u32, hz: u32) -> bool {
    if current_mode(device).is_some_and(|m| (m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency) == (w, h, hz)) {
        return true;
    }
    let name = wide(device);
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmDisplayFrequency: hz,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
        ..Default::default()
    };
    // Saved for every desktop: a mode set for the current desktop only can be
    // undone when the lock screen comes up.
    let set = |dm: &DEVMODEW| {
        [CDS_UPDATEREGISTRY | CDS_GLOBAL, CDS_TYPE(0)].into_iter().any(|flags| unsafe {
            ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(dm), None, flags, None) == DISP_CHANGE_SUCCESSFUL
        })
    };
    if set(&dm) {
        return true;
    }
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
    set(&dm)
}

/// Places screens on the desktop: (GDI name, left, top); the first becomes
/// the main screen.
pub fn arrange(places: &[(String, i32, i32)]) {
    for (i, (device, x, y)) in places.iter().enumerate() {
        let name = wide(device);
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        dm.dmFields = DM_POSITION;
        dm.Anonymous1.Anonymous2.dmPosition = windows::Win32::Foundation::POINTL { x: *x, y: *y };
        let mut flags = CDS_UPDATEREGISTRY | CDS_NORESET;
        if i == 0 {
            flags |= CDS_SET_PRIMARY;
        }
        unsafe {
            let _ = ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&dm), None, flags, None);
        }
    }
    unsafe {
        let _ = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
    }
}

fn apply(device: &str, w: u32, h: u32) -> bool {
    let name = wide(device);
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
        ..Default::default()
    };
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&mut dm), None, CDS_TYPE(0), None) };
    r == DISP_CHANGE_SUCCESSFUL
}

pub fn restore(device: Option<&str>) {
    let mut guard = ORIGINAL.lock().unwrap();
    let Some(map) = guard.as_mut() else { return };
    let keys: Vec<String> = map.keys().filter(|k| device.is_none_or(|d| d == k.as_str())).cloned().collect();
    for k in keys {
        if let Some((w, h)) = map.remove(&k) {
            apply(&k, w, h);
        }
    }
}
