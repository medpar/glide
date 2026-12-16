//! Windows helpers for the app: the name of this Windows, secrets kept for
//! this user, the log, and window pictures for test runs.

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Security::Cryptography::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

/// "Windows 11 Pro 24H2", as the Windows host names its system.
pub fn os_name() -> String {
    use windows::Win32::System::Registry::*;
    let read = |name: windows::core::PCWSTR| -> Option<String> {
        let mut buf = [0u16; 128];
        let mut size = (buf.len() * 2) as u32;
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
                name,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut size),
            )
            .ok()
            .ok()?;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        Some(String::from_utf16_lossy(&buf[..len]))
    };
    let product = read(w!("ProductName")).unwrap_or_else(|| "Windows".into());
    let build: u32 = read(w!("CurrentBuildNumber")).and_then(|b| b.parse().ok()).unwrap_or(0);
    // ProductName still says "Windows 10" on Windows 11.
    let product = if build >= 22000 { product.replace("Windows 10", "Windows 11") } else { product };
    match read(w!("DisplayVersion")) {
        Some(v) => format!("{product} {v}"),
        None => product,
    }
}

/// Ties what's kept to Glide Connect as well as to the Windows user.
const ENTROPY: &[u8] = b"Glide Connect";

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
}

fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    unsafe {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        v
    }
}

/// Encrypts `text` so only this Windows user can read it (DPAPI), as base64.
pub fn protect(text: &str) -> Option<String> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    let entropy = blob(ENTROPY);
    unsafe {
        CryptProtectData(&blob(text.as_bytes()), w!("Glide Connect"), Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
    }
    Some(B64.encode(take(out)))
}

pub fn unprotect(b64: &str) -> Option<String> {
    let data = B64.decode(b64.trim()).ok()?;
    let mut out = CRYPT_INTEGER_BLOB::default();
    let entropy = blob(ENTROPY);
    unsafe {
        CryptUnprotectData(&blob(&data), None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
    }
    String::from_utf8(take(out)).ok()
}

/// Daily log files in `dir`, the last five kept, as the Windows host does.
pub fn log_to(dir: &str) {
    let _ = std::fs::create_dir_all(dir);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,quinn=warn".into());
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("glide-connect")
        .filename_suffix("log")
        .max_log_files(5)
        .build(dir);
    if let Ok(appender) = appender {
        let (writer, guard) = tracing_appender::non_blocking(appender);
        std::mem::forget(guard);
        let _ = tracing_subscriber::fmt().with_writer(writer).with_ansi(false).with_env_filter(filter).try_init();
    }
}

/// The refresh rate of the screen the window is on, in Hz (60 if unknown).
pub fn refresh_hz(hwnd: isize) -> u32 {
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as _), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return 60;
        }
        let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if !EnumDisplaySettingsW(windows::core::PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool() {
            return 60;
        }
        // 0 and 1 mean the hardware's default rate.
        if mode.dmDisplayFrequency > 1 { mode.dmDisplayFrequency } else { 60 }
    }
}

/// Leaves the window out of screen captures, or puts it back.
pub fn exclude_from_capture(hwnd: isize, exclude: bool) {
    let affinity = if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    unsafe {
        let _ = SetWindowDisplayAffinity(HWND(hwnd as _), affinity);
    }
}

/// What the window shows on screen, frame included, as PNG at `path`.
pub fn screenshot(hwnd: isize, path: &str) -> Result<()> {
    let hwnd = HWND(hwnd as _);
    let mut affinity = 0u32;
    let excluded = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok() && affinity != WDA_NONE.0;
    if excluded {
        // A window left out of captures would come out blank; show it to
        // the capture for as long as it takes.
        exclude_from_capture(hwnd.0 as isize, false);
        std::thread::sleep(Duration::from_millis(200));
    }
    let r = grab(hwnd);
    if excluded {
        exclude_from_capture(hwnd.0 as isize, true);
    }
    let (w, h, bgra) = r?;
    let rgb: Vec<u8> = bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
    let mut png_data = Vec::new();
    let mut encoder = png::Encoder::new(&mut png_data, w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&rgb)?;
    writer.finish()?;
    std::fs::write(path, png_data).with_context(|| format!("writing {path}"))
}

/// The window's pixels on screen (its visible frame, without the invisible
/// resize borders): width, height and top-down BGRA rows.
fn grab(hwnd: HWND) -> Result<(u32, u32, Vec<u8>)> {
    let mut rect = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut rect as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).is_err() {
            GetWindowRect(hwnd, &mut rect)?;
        }
    }
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    anyhow::ensure!(w > 0 && h > 0, "window has no size");
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bitmap.into());
        let copied = BitBlt(mem, 0, 0, w, h, Some(screen), rect.left, rect.top, SRCCOPY | CAPTUREBLT);
        SelectObject(mem, old);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mem, bitmap, 0, h as u32, Some(bgra.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        copied.context("BitBlt")?;
        anyhow::ensure!(lines == h, "GetDIBits");
        Ok((w as u32, h as u32, bgra))
    }
}
