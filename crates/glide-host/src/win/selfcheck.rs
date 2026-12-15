//! Health report. The PC checks what Glide can use on it (the hardware video
//! encoder on synthetic frames, the virtual display driver, the lid and sleep
//! settings, Windows' signing mode) and sends the result, with Glide's own log
//! lines about displays, encoders and updates, sealed to the release Mac's
//! report key: the relay only ever holds ciphertext. No names, addresses,
//! pictures or typed text are included.
//!
//! Sent about two minutes after the service starts (so after every update),
//! again a little after each session ends, and once a day.

use crate::server::Host;
use anyhow::{Context, Result};
use base64::Engine;
use glide_core::Codec;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};
use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Threading::{GetExitCodeProcess, TerminateProcess, WaitForSingleObject};
use windows::core::HSTRING;

/// X25519 key the reports are sealed to; its private half stays on the release
/// Mac (`glide-release open-report`). `GLIDE_REPORT_KEY` at build time replaces it.
pub const REPORT_KEY: &str = match option_env!("GLIDE_REPORT_KEY") {
    Some(k) => k,
    None => "rsWcrioch4W6vBcmwqheN3bXNBSDCqvASs-5fEjbhTU",
};

/// Size the encoders are tried at: a little larger than a MacBook screen.
const TEST_SIZE: (u32, u32) = (1920, 1080);
const TEST_FRAMES: usize = 180;

pub fn spawn(host: Arc<Host>) {
    let _ = std::thread::Builder::new().name("health".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(150));
        let mut probe: Option<Value> = None;
        let mut next = Instant::now();
        let mut was_busy = false;
        loop {
            let busy = host.status().borrow().session.is_some();
            if was_busy && !busy {
                // After the PC's own screens are back.
                next = Instant::now() + Duration::from_secs(10);
            }
            was_busy = busy;
            if !busy && Instant::now() >= next {
                let p = probe.get_or_insert_with(run_probe);
                next = match send(&host, p) {
                    Ok(n) => {
                        info!("health report sent ({n} bytes)");
                        Instant::now() + Duration::from_secs(24 * 3600)
                    }
                    Err(e) => {
                        warn!("health report not sent: {e:#}");
                        Instant::now() + Duration::from_secs(15 * 60)
                    }
                };
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

fn send(host: &Host, probe: &Value) -> Result<usize> {
    let cfg = host.store().snapshot();
    let mut report = json!({
        "version": glide_core::VERSION,
        "sent_unix": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "windows": super::engine::os_name(),
        "signing": signing(),
        "power": super::power::health(),
        "virtual_display": super::vdisplay::health(),
        "virtual_audio": super::vaudio::health(),
        "auto_update": cfg.auto_update,
        "update": super::update::state(),
        "probe": probe,
        "log": log_lines(),
    });
    // Keep within one sealed message, dropping the oldest log lines first.
    let mut plain = serde_json::to_vec(&report)?;
    while plain.len() > glide_core::crypto::REPORT_MAX - 64 {
        let Some(lines) = report["log"].as_array_mut().filter(|l| !l.is_empty()) else { break };
        let drop = (lines.len() / 4).max(1);
        lines.drain(..drop);
        plain = serde_json::to_vec(&report)?;
    }
    let key: [u8; 32] = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(REPORT_KEY)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad report key"))?;
    let sealed = glide_core::crypto::seal_report(&key, &plain)?;
    let relay = glide_core::relay::Relay::new(&cfg.relay);
    let url = relay.report_url(&cfg.host_id, &host.store().identity(), &sealed);
    glide_core::ws::http_post(&url, &sealed, 4096).context("posting the report")?;
    Ok(sealed.len())
}

/// Runs `glide.exe --self-check` where sessions run: as SYSTEM in the console
/// session, on the graphics adapter the PC's screens use.
fn run_probe() -> Value {
    let out = super::data_dir().join("selfcheck.json");
    let _ = std::fs::remove_file(&out);
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0xFFFF_FFFF {
        return json!({ "error": "nobody at the console" });
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return json!({ "error": format!("{e:#}") }),
    };
    let cmdline = format!("\"{}\" --self-check \"{}\"", exe.display(), out.display());
    let process = match super::agent::spawn_system_in_session(session, &cmdline) {
        Ok(p) => p,
        Err(e) => return json!({ "error": format!("{e:#}") }),
    };
    let waited = unsafe { WaitForSingleObject(process, 120_000) };
    let mut code = 0u32;
    unsafe {
        if waited == WAIT_TIMEOUT {
            let _ = TerminateProcess(process, 1);
        }
        let _ = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
    }
    match std::fs::read(&out).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        Some(v) => v,
        None if waited == WAIT_TIMEOUT => json!({ "error": "the test took over two minutes" }),
        None => json!({ "error": format!("the test ended with code {code:#x} and no result") }),
    }
}

// ---------------------------------------------------------------- the test itself

/// `glide.exe --self-check <file>`: try the encoders a session would use.
pub fn probe_main(out: &str) -> Result<()> {
    let result = probe();
    std::fs::write(out, serde_json::to_vec_pretty(&result)?)?;
    Ok(())
}

fn probe() -> Value {
    // As the session engine sets up its thread.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    super::mft::startup();
    let mut v = json!({
        "session": super::desktop::current_session(),
        "screens": super::capture::display_infos()
            .iter()
            .map(|d| format!("{}: {} x {}, {} Hz, {} %", d.name, d.width, d.height, d.refresh_hz, d.scale_percent))
            .collect::<Vec<_>>(),
    });
    let adapters = adapters();
    v["adapters"] = json!(adapters.iter().map(|a| a.1.clone()).collect::<Vec<_>>());
    let (w, h) = TEST_SIZE;
    let images = test_images(w, h);
    v["software"] = software_test(w, h, &images);
    let Some((adapter, name)) = adapters.into_iter().find(|a| !a.2).map(|a| (a.0, a.1)) else {
        v["hardware"] = json!({ "error": "no graphics adapter besides Windows' software one" });
        return v;
    };
    let (device, context) = match super::capture::create_device(&adapter) {
        Ok(d) => d,
        Err(e) => {
            v["hardware"] = json!({ "adapter": name, "error": format!("{e:#}") });
            return v;
        }
    };
    v["hardware"] = json!({
        "adapter": name,
        "hevc10_120": encode_test(&device, &context, Codec::Hevc, w, h, 120, true, &images),
        "hevc_120": encode_test(&device, &context, Codec::Hevc, w, h, 120, false, &images),
        "h264_120": encode_test(&device, &context, Codec::H264, w, h, 120, false, &images),
        "h264_60": encode_test(&device, &context, Codec::H264, w, h, 60, false, &images),
    });
    v
}

fn adapters() -> Vec<(IDXGIAdapter1, String, bool)> {
    let mut list = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return list };
    for i in 0..16 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { continue };
        let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
        let software = desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
        list.push((adapter, name, software));
    }
    list
}

#[allow(clippy::too_many_arguments)]
fn encode_test(device: &ID3D11Device, context: &ID3D11DeviceContext, codec: Codec, w: u32, h: u32, fps: u32, ten_bit: bool, images: &[Vec<u8>]) -> Value {
    let run = || -> Result<Value> {
        use super::capture::{Converter, texture};
        use super::mft::MfEncoder;
        let src = texture(device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32)?;
        let started = Instant::now();
        // As a session does: a hardware encoder that refuses 120 frames a second runs at 60.
        let (mut enc, note) = match MfEncoder::new(device, codec, w, h, fps, 20_000, true, ten_bit) {
            Ok(e) => (e, None),
            Err(e) if fps > 60 => (MfEncoder::new(device, codec, w, h, 60, 20_000, true, ten_bit)?, Some(format!("{fps} fps refused: {e:#}"))),
            Err(e) => return Err(e),
        };
        let mut conv = Converter::new(device, context, &src, w, h, w, h, enc.fps, enc.full_range, enc.ten_bit).context("GPU colour conversion")?;
        let setup_ms = ms(started.elapsed());
        let (mut times, mut pictures, mut bytes, mut headers) = (Vec::new(), 0usize, 0usize, false);
        for i in 0..TEST_FRAMES {
            let img = &images[i % images.len()];
            unsafe { context.UpdateSubresource(&src, 0, None, img.as_ptr() as *const _, w * 4, 0) };
            let t = Instant::now();
            let nv12 = conv.convert()?;
            if let Some((data, _)) = enc.encode(&nv12, i == 0).with_context(|| format!("frame {i}"))? {
                if pictures == 0 {
                    headers = super::mft::has_parameter_sets(&data, codec);
                }
                pictures += 1;
                bytes += data.len();
            }
            times.push(ms(t.elapsed()));
        }
        Ok(json!({
            "ok": pictures > 0 && headers,
            "encoder": enc.name,
            "ten_bit": enc.ten_bit,
            "full_range": enc.full_range,
            "size": format!("{w} x {h}"),
            "fps": enc.fps,
            "note": note,
            "setup_ms": setup_ms,
            "frames": TEST_FRAMES,
            "pictures": pictures,
            "starts_with_headers": headers,
            "kbit_per_picture": bytes * 8 / 1000 / pictures.max(1),
            "ms_per_frame": stats(&mut times),
        }))
    };
    run().unwrap_or_else(|e| json!({ "ok": false, "error": format!("{e:#}") }))
}

fn software_test(w: u32, h: u32, images: &[Vec<u8>]) -> Value {
    let run = || -> Result<Value> {
        let (wu, hu) = (w as usize, h as usize);
        let mut enc = crate::h264::SoftEncoder::new(wu, hu, 20_000, 60.0)?;
        let (mut y, mut u, mut v) = (vec![0u8; wu * hu], vec![128u8; wu * hu / 4], vec![128u8; wu * hu / 4]);
        let mut times = Vec::new();
        for i in 0..40 {
            let t = Instant::now();
            crate::h264::bgra_to_i420(&images[i % images.len()], wu * 4, wu, hu, &mut y, &mut u, &mut v);
            enc.encode(&y, &u, &v, (wu, wu / 2, wu / 2))?;
            times.push(ms(t.elapsed()));
        }
        Ok(json!({ "ok": true, "encoder": "OpenH264 (software)", "size": format!("{w} x {h}"), "ms_per_frame": stats(&mut times) }))
    };
    run().unwrap_or_else(|e| json!({ "ok": false, "error": format!("{e:#}") }))
}

/// Pages of "text" scrolling a few lines per frame, with a colour band: close
/// to what an encoder sees while someone scrolls a document.
fn test_images(w: u32, h: u32) -> Vec<Vec<u8>> {
    (0..4u32)
        .map(|k| {
            let mut b = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                let row = y + k * 9;
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    let (r, g, bl) = if y > h * 2 / 3 && x < w / 3 {
                        ((x * 255 / w) as u8, (y * 255 / h) as u8, (((x + row) * 3) % 255) as u8)
                    } else {
                        let hash = (x / 2).wrapping_mul(2_654_435_761) ^ (row / 18).wrapping_mul(40_503);
                        let ink = row % 18 < 11 && (hash >> 13) % 3 != 0 && (x / 6) % 9 != 0;
                        if ink { (35, 35, 40) } else { (246, 246, 248) }
                    };
                    b[i] = bl;
                    b[i + 1] = g;
                    b[i + 2] = r;
                    b[i + 3] = 255;
                }
            }
            b
        })
        .collect()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn stats(v: &mut [f64]) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let pick = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    let round = |x: f64| (x * 10.0).round() / 10.0;
    json!({ "median": round(pick(0.5)), "p95": round(pick(0.95)), "max": round(v[v.len() - 1]) })
}

// ---------------------------------------------------------------- the rest of the report

fn reg_dword(key: &str, name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut size))
            .ok()
            .ok()?;
    }
    Some(v)
}

fn reg_sz(key: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut size))
            .ok()
            .ok()?;
    }
    let n = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// What decides whether Windows loads drivers and unsigned programs.
fn signing() -> Value {
    let start = reg_sz(r"SYSTEM\CurrentControlSet\Control", "SystemStartOptions").unwrap_or_default();
    json!({
        "test_mode": start.to_ascii_uppercase().contains("TESTSIGNING"),
        "secure_boot": reg_dword(r"SYSTEM\CurrentControlSet\Control\SecureBoot\State", "UEFISecureBootEnabled").map(|v| v == 1),
        "memory_integrity": reg_dword(r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity", "Enabled").map(|v| v == 1),
        "smart_app_control": reg_dword(r"SYSTEM\CurrentControlSet\Control\CI\Policy", "VerifiedAndReputablePolicyState").map(|v| match v {
            0 => "off",
            1 => "on",
            2 => "evaluation",
            _ => "unknown",
        }),
    })
}

/// Glide's own lines about displays, encoders, sessions and updates.
fn log_lines() -> Vec<String> {
    let dir = super::data_dir().join("logs");
    let mut lines: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let ours = ["service", "agent", "selfcheck", "install"].iter().any(|p| name.starts_with(p));
        if !ours || !name.ends_with(".log") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(entry.path()) {
            lines.extend(text.lines().filter_map(keep));
        }
    }
    // Lines start with their time, so sorting puts them in order.
    lines.sort();
    let n = lines.len();
    lines.split_off(n.saturating_sub(150))
}

fn keep(line: &str) -> Option<String> {
    const WANTED: [&str; 22] = [
        "virtual display",
        "virtual monitor",
        "virtual audio",
        "microphone:",
        "camera:",
        "Glide Camera",
        "capturing ",
        "encoder",
        "GPU conversion",
        "service started",
        "agent running",
        "failed",
        "update",
        "power:",
        "unlock",
        "session started with",
        "session with",
        "not admitted",
        "path is now",
        "engine exited",
        "health report",
        "frame rate",
    ];
    if line.contains("incoming session") || !WANTED.iter().any(|w| line.contains(w)) {
        return None;
    }
    let mut l = line.to_string();
    // Without the Mac's name.
    if let (Some(i), Some(j)) = (l.find("session started with "), l.rfind(" (")) {
        if j > i {
            l = format!("{}session started ({}", &l[..i], &l[j + 2..]);
        }
    }
    if let (Some(i), Some(j)) = (l.find("session with "), l.find(" ended:")) {
        if j > i {
            l = format!("{}session ended:{}", &l[..i], &l[j + 7..]);
        }
    }
    if let (Some(i), Some(j)) = (l.find("session from "), l.find(" not admitted")) {
        if j > i {
            l = format!("{}session not admitted{}", &l[..i], &l[j + 13..]);
        }
    }
    Some(scrub_addresses(&l).chars().take(300).collect())
}

/// Replaces anything that looks like an IP address.
fn scrub_addresses(s: &str) -> String {
    let words: Vec<&str> = s.split(' ').collect();
    words
        .iter()
        .enumerate()
        .map(|(i, &word)| {
            // A driver's version looks just like an IPv4 address.
            let version = i > 0 && matches!(words[i - 1].to_ascii_lowercase().as_str(), "driver" | "version");
            let w: String = word.chars().filter(|c| !"()[],;".contains(*c)).collect();
            let v4 = w.split(':').next().is_some_and(|a| {
                let parts: Vec<&str> = a.split('.').collect();
                parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
            });
            let v6 = w.matches(':').count() >= 3 && w.bytes().all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.' || b == b'%');
            if (v4 && !version) || v6 { "<address>" } else { word }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_lines_lose_names_and_addresses() {
        let k = super::keep;
        assert_eq!(
            k("2026-12-14T10:00:00Z INFO glide::server: session started with Alex's MacBook (macOS 26.1 1.0.7)").unwrap(),
            "2026-12-14T10:00:00Z INFO glide::server: session started (macOS 26.1 1.0.7)"
        );
        assert_eq!(
            k("2026-12-14T10:00:00Z INFO glide::server: session with Alex's MacBook ended: closed by the Mac").unwrap(),
            "2026-12-14T10:00:00Z INFO glide::server: session ended: closed by the Mac"
        );
        assert!(k("2026-12-14T10:00:00Z INFO glide::server: incoming session from Mac (1.2.3.4)").is_none());
        assert_eq!(
            k("x WARN glide: direct path failed to 192.168.1.20:5000 and [2a01:4f8::1]:443").unwrap(),
            "x WARN glide: direct path failed to <address> and <address>"
        );
        assert!(k("x INFO glide: listening on relay as 123 456 789").is_none());
        assert_eq!(
            k("x INFO glide::win::vdisplay: virtual display driver 26.12.3.103 installed").unwrap(),
            "x INFO glide::win::vdisplay: virtual display driver 26.12.3.103 installed"
        );
    }
}
