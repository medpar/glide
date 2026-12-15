//! Test client: connects to a host, decodes the stream, drives input and the
//! clipboard, and prints what it saw. Exits non-zero when a check fails.
//!
//! glide-cli --relay URL --id ID [--password PW] [--state DIR] [--seconds N] [--no-direct]
//!           [--min-frames N] [--expect-echo] [--audio | --expect-audio] [--save-frame FILE.bmp]
//!           [--unlock SECRET]   (expects a locked PC and unlocks it with SECRET)
//!           [--clip-image WxH]  (copies a picture instead of text; pictures from the PC are printed)
//!           [--devices]         (offers a microphone and camera; sends a tone and a test picture)
//!           [--extra-display WxH] (asks for a second monitor beside the first; decodes it, clicks on it)
//! glide-cli ... --files [--send PATH] [--paste PATH] [--fetch-to DIR] [--share DIR [--seconds N]]
//!
//! glide-cli [--relay URL] [--password PW] [--state DIR] [--no-direct] --ssh-proxy ID
//!           (ssh's ProxyCommand: the SSH connection on stdin and stdout)

use anyhow::{Context, Result, bail};
use glide_client::client::{self, Cmd, ConnectConfig, Event};
use glide_core::crypto::{Identity, b64};
use glide_core::*;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

/// "1920x1080" → (1920, 1080)
fn size_arg(args: &[String], name: &str) -> Option<(u32, u32)> {
    let v = arg(args, name)?;
    let (w, h) = v.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

#[derive(Default)]
struct Seen {
    connected: bool,
    paired_now: bool,
    host_key: Option<String>,
    frames: u32,
    decoded: u32,
    keyframes: u32,
    decode_errors: u32,
    sizes: Vec<(u16, u16)>,
    clipboard: Option<String>,
    cursor: bool,
    path: String,
    disconnected: Option<(String, Option<String>)>,
    need_password: bool,
    last_stats: Option<String>,
    /// (when, host frames a second, host encode ms) from each stats report.
    host_hist: Vec<(Instant, f32, f32)>,
    /// Arrival times of frames while `record` is on.
    record: bool,
    arrivals: Vec<Instant>,
    latencies: Vec<f32>,
    last_frame: Option<Instant>,
    rtt_ms: f32,
    last_rgb: Option<(usize, usize, Vec<u8>)>,
    audio_packets: u32,
    audio_frames: usize,
    audio_energy: f32,
    /// Desktop states in the order the PC reported them.
    desktops: Vec<DesktopState>,
    /// --devices: what the PC reported, and what was sent.
    mic_state: Option<DeviceState>,
    camera_state: Option<DeviceState>,
    camera_format: Option<CameraFormat>,
    camera_key: bool,
    mic_sent: u32,
    camera_sent: u32,
    /// --extra-display: frames of display 1 received and decoded.
    extra_frames: u32,
    extra_decoded: u32,
    extra_errors: u32,
    extra_sizes: Vec<(u16, u16)>,
}

/// --devices: sends a tone as the microphone and a moving test picture as
/// the camera, each only while the PC reports an app using it.
fn send_devices(handle: client::Handle, seen: Arc<Mutex<Seen>>, stop: Arc<std::sync::atomic::AtomicBool>) {
    use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType};
    use openh264::formats::YUVSlices;
    let mut voice = glide_core::audio::Encoder::new_voice(40_000).expect("opus");
    let mut tone = glide_core::audio::TestTone::new();
    let mut seq = 0u32;
    let mut cam: Option<(Encoder, usize, usize)> = None;
    let mut frame = 0u32;
    let mut next_pic = Instant::now();
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let (mic_on, format, key) = {
            let mut s = seen.lock().unwrap();
            let key = std::mem::take(&mut s.camera_key);
            (s.mic_state == Some(DeviceState::InUse), s.camera_format.filter(|_| s.camera_state == Some(DeviceState::InUse)), key)
        };
        if mic_on {
            if let Some(data) = voice.encode(&tone.frame()) {
                handle.send(Cmd::Mic { seq, data });
                seq = seq.wrapping_add(1);
                seen.lock().unwrap().mic_sent += 1;
            }
        }
        if let Some(f) = format {
            let (w, h) = (f.width as usize & !1, f.height as usize & !1);
            if cam.as_ref().is_none_or(|c| (c.1, c.2) != (w, h)) {
                let cfg = EncoderConfig::new().bitrate(BitRate::from_bps(1_500_000)).max_frame_rate(FrameRate::from_hz(30.0));
                cam = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg).ok().map(|e| (e, w, h));
            }
            if Instant::now() >= next_pic {
                next_pic += Duration::from_millis(33);
                if let Some((enc, w, h)) = &mut cam {
                    if key {
                        enc.force_intra_frame();
                    }
                    let (w, h) = (*w, *h);
                    let y: Vec<u8> = (0..w * h).map(|i| ((i % w + frame as usize * 4) % 220 + 16) as u8).collect();
                    let (u, v) = (vec![100u8; w * h / 4], vec![150u8; w * h / 4]);
                    if let Ok(bs) = enc.encode(&YUVSlices::new((&y, &u, &v), (w, h), (w, w / 2, w / 2))) {
                        let keyframe = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
                        let data = bs.to_vec();
                        if !data.is_empty() {
                            let header = VideoHeader {
                                frame_id: frame,
                                flags: if keyframe { video_flags::KEYFRAME } else { 0 },
                                codec: Codec::H264,
                                width: w as u16,
                                height: h as u16,
                                capture_us: now_us(),
                                encode_us: 0,
                            };
                            handle.send(Cmd::Camera { header, data });
                            frame += 1;
                            seen.lock().unwrap().camera_sent += 1;
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// --files: the files tunnel on its own. Sends `--send PATH` (dropped) and
/// `--paste PATH`, fetches the PC's clipboard files into `--fetch-to DIR`,
/// and shares `--share DIR`, then waits `--seconds` (for a WebDAV client).
fn files_mode(args: &[String], cfg: ConnectConfig) -> Result<()> {
    use glide_client::files::{Cmd as FCmd, Event as FEvent};
    use glide_core::files::Purpose;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let (tx, rx) = std::sync::mpsc::channel::<FEvent>();
    let tx = Mutex::new(tx);
    let handle = glide_client::files::spawn(rt.handle(), cfg, Arc::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    }));
    let clip_token = std::cell::Cell::new(None::<u64>);
    let wait = |what: &str, secs: u64, mut pred: Box<dyn FnMut(&FEvent) -> bool + '_>| -> Result<FEvent> {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(e) => {
                    if !matches!(e, FEvent::Progress { .. }) {
                        println!("files: {e:?}");
                    }
                    if let FEvent::Clipboard { token, entries } = &e {
                        clip_token.set((!entries.is_empty()).then_some(*token));
                    }
                    if let FEvent::Closed { reason } = &e {
                        bail!("RESULT: FAILED (files closed while waiting for {what}: {reason})");
                    }
                    if pred(&e) {
                        return Ok(e);
                    }
                }
                Err(_) => bail!("RESULT: FAILED (no {what})"),
            }
        }
    };
    wait("open", 30, Box::new(|e| matches!(e, FEvent::Open)))?;
    let mut xfer = 1;
    for (flag, purpose) in [("--send", Purpose::Drop), ("--paste", Purpose::Paste)] {
        if let Some(p) = arg(args, flag) {
            let t = Instant::now();
            handle.send(FCmd::Send { xfer, paths: vec![p.into()], purpose });
            let x = xfer;
            wait("done", 120, Box::new(move |e| matches!(e, FEvent::Done { xfer, .. } | FEvent::Failed { xfer, .. } if *xfer == x)))
                .and_then(|e| match e {
                    FEvent::Done { place, .. } => {
                        println!("{flag}: placed in {place} after {} ms", t.elapsed().as_millis());
                        Ok(())
                    }
                    other => bail!("RESULT: FAILED ({flag}: {other:?})"),
                })?;
            xfer += 1;
        }
    }
    if let Some(dest) = arg(args, "--fetch-to") {
        if clip_token.get().is_none() {
            wait("clipboard files", 10, Box::new(|e| matches!(e, FEvent::Clipboard { entries, .. } if !entries.is_empty())))?;
        }
        let token = clip_token.get().unwrap_or_default();
        handle.send(FCmd::Fetch { xfer, token, dest: dest.into() });
        let x = xfer;
        match wait("fetched", 120, Box::new(move |e| matches!(e, FEvent::Fetched { xfer, .. } | FEvent::Failed { xfer, .. } if *xfer == x)))? {
            FEvent::Fetched { paths, .. } => println!("fetched: {paths:?}"),
            other => bail!("RESULT: FAILED (fetch: {other:?})"),
        }
    }
    if let Some(dir) = arg(args, "--share") {
        handle.send(FCmd::Share { label: "Mac".into(), folders: vec![("Shared".into(), dir.into(), false)] });
        match wait("shared", 30, Box::new(|e| matches!(e, FEvent::Shared { .. })))? {
            FEvent::Shared { drive: Some(d), .. } => println!("shared as {d}"),
            other => bail!("RESULT: FAILED (share: {other:?})"),
        }
        let secs: u64 = arg(args, "--seconds").and_then(|s| s.parse().ok()).unwrap_or(5);
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if let Ok(e) = rx.recv_timeout(Duration::from_millis(200)) {
                println!("files: {e:?}");
            }
        }
    }
    println!("RESULT: OK");
    Ok(())
}

/// `ssh -o ProxyCommand="glide-cli ... --ssh-proxy %h"`: stdout carries
/// SSH and nothing else.
fn ssh_proxy(args: &[String], id: String) -> ! {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let run = || -> Result<()> {
        let state = PathBuf::from(arg(args, "--state").unwrap_or_else(|| ".glide-cli".into()));
        std::fs::create_dir_all(&state)?;
        let id_path = state.join("identity");
        let identity = match std::fs::read_to_string(&id_path) {
            Ok(s) => s.trim().to_string(),
            Err(_) => {
                let s = b64(&Identity::generate().to_bytes());
                std::fs::write(&id_path, &s)?;
                s
            }
        };
        let pin_path = state.join(format!("pin-{}", id.replace(' ', "")));
        let pinned = std::fs::read_to_string(&pin_path).ok().map(|s| s.trim().to_string());
        let cfg = ConnectConfig {
            relay: arg(args, "--relay").unwrap_or_else(|| DEFAULT_RELAY.into()),
            host_id: id,
            identity,
            name: "glide-cli".into(),
            os: std::env::consts::OS.into(),
            pinned_host_key: pinned.clone(),
            password: arg(args, "--password"),
            direct: !args.iter().any(|a| a == "--no-direct"),
            ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        rt.block_on(async {
            let (input, output) = glide_client::tunnel::stdio()?;
            glide_client::tunnel::run(cfg, "ssh", input, output, |opened| {
                if pinned.is_none() {
                    let _ = std::fs::write(&pin_path, &opened.host_key);
                }
            })
            .await
        })
    };
    let code = match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("glide: {e:#}");
            1
        }
    };
    // Don't wait for the thread still reading stdin.
    std::process::exit(code)
}

fn main() -> Result<()> {
    {
        let args: Vec<String> = std::env::args().collect();
        if let Some(id) = arg(&args, "--ssh-proxy") {
            ssh_proxy(&args, id);
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let args: Vec<String> = std::env::args().collect();
    let relay = arg(&args, "--relay").context("--relay")?;
    let id = arg(&args, "--id").context("--id")?;
    let password = arg(&args, "--password");
    let seconds: u64 = arg(&args, "--seconds").and_then(|s| s.parse().ok()).unwrap_or(6);
    let state = PathBuf::from(arg(&args, "--state").unwrap_or_else(|| ".glide-cli".into()));
    std::fs::create_dir_all(&state)?;
    let id_path = state.join("identity");
    let identity = match std::fs::read_to_string(&id_path) {
        Ok(s) => s.trim().to_string(),
        Err(_) => {
            let s = b64(&Identity::generate().to_bytes());
            std::fs::write(&id_path, &s)?;
            s
        }
    };
    let pin_path = state.join(format!("pin-{id}"));
    let pinned = std::fs::read_to_string(&pin_path).ok().map(|s| s.trim().to_string());

    let cfg = ConnectConfig {
        relay,
        host_id: id.clone(),
        identity,
        name: "glide-cli".into(),
        os: std::env::consts::OS.into(),
        pinned_host_key: pinned.clone(),
        password: password.clone(),
        direct: !args.iter().any(|a| a == "--no-direct"),
        sound: if args.iter().any(|a| a == "--audio" || a == "--expect-audio") { SoundMode::OnThisMac } else { SoundMode::OnRemote },
        // Ask the PC to fit its desktop to this size, as the Mac app does.
        resolution: size_arg(&args, "--resolution"),
        scale_percent: arg(&args, "--scale").and_then(|s| s.parse().ok()).unwrap_or(0),
        full_range: args.iter().any(|a| a == "--full-range"),
        // The viewer's frame rate; a ProMotion Mac asks for 120.
        max_fps: arg(&args, "--fps").and_then(|s| s.parse().ok()).unwrap_or(60),
        ..Default::default()
    };
    if args.iter().any(|a| a == "--files") {
        return files_mode(&args, cfg);
    }
    let cfg_resolution = cfg.resolution;

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let decoder = Arc::new(Mutex::new(openh264::decoder::Decoder::new()?));
    let extra_decoder = Mutex::new(openh264::decoder::Decoder::new()?);
    let save_frame = arg(&args, "--save-frame");
    let keep_frames = save_frame.is_some();
    let audio = Mutex::new(glide_core::audio::Decoder::new().context("opus decoder")?);
    let s2 = seen.clone();
    let events: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(move |e| {
        let mut s = s2.lock().unwrap();
        match e {
            Event::Status { stage, wrong } => {
                println!("status: {stage}{}", if wrong { " (wrong)" } else { "" });
                if stage == "need_password" {
                    s.need_password = true;
                }
            }
            Event::Connected { host, host_key, paired_now } => {
                println!(
                    "connected to {} ({}), displays {:?}, desktop {:?}, paired_now={paired_now}",
                    host.name,
                    host.os,
                    host.displays.iter().map(|d| (d.width, d.height)).collect::<Vec<_>>(),
                    host.desktop
                );
                s.desktops.push(host.desktop);
                s.connected = true;
                s.paired_now = paired_now;
                s.host_key = Some(host_key);
            }
            Event::Video { header, data, latency_us } => {
                s.frames += 1;
                s.last_frame = Some(Instant::now());
                if s.record {
                    s.arrivals.push(Instant::now());
                }
                if header.is_keyframe() {
                    s.keyframes += 1;
                }
                if latency_us >= 0 {
                    s.latencies.push(latency_us as f32 / 1000.0);
                }
                if !s.sizes.contains(&(header.width, header.height)) {
                    s.sizes.push((header.width, header.height));
                }
                match decoder.lock().unwrap().decode(&data) {
                    Ok(Some(yuv)) => {
                        s.decoded += 1;
                        if keep_frames {
                            use openh264::formats::YUVSource;
                            let (w, h) = yuv.dimensions();
                            let mut rgb = vec![0u8; w * h * 3];
                            yuv.write_rgb8(&mut rgb);
                            s.last_rgb = Some((w, h, rgb));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => s.decode_errors += 1,
                }
            }
            Event::Clipboard(items) => {
                if let Some(t) = items.iter().find(|i| i.kind == ClipKind::Text) {
                    s.clipboard = Some(String::from_utf8_lossy(&t.data).into());
                }
                for i in items.iter().filter(|i| i.kind == ClipKind::Png) {
                    match png_size(&i.data) {
                        Some((w, h)) => println!("clipboard image: {w}x{h}, {} bytes", i.data.len()),
                        None => println!("clipboard image: not a PNG"),
                    }
                }
            }
            Event::Cursor { .. } => s.cursor = true,
            Event::Path(p) => {
                println!("path: {p:?}");
                s.path = format!("{p:?}");
            }
            Event::Stats(st) => {
                s.rtt_ms = st.rtt_ms;
                if let Some(h) = &st.host {
                    s.host_hist.push((Instant::now(), h.fps, h.encode_ms));
                }
                s.last_stats = Some(serde_json::to_string(&st).unwrap_or_default());
            }
            Event::Disconnected { code, message } => {
                println!("disconnected: {code} {}", message.clone().unwrap_or_default());
                s.disconnected = Some((code.into(), message));
            }
            Event::Audio { seq, data } => {
                let mut pcm = Vec::new();
                if audio.lock().unwrap().decode(seq, &data, &mut pcm) {
                    s.audio_packets += 1;
                    s.audio_frames += pcm.len() / 2;
                    s.audio_energy += pcm.iter().map(|v| v * v).sum::<f32>();
                }
            }
            Event::Devices { mic, camera, camera_format } => {
                println!("devices: microphone {mic:?}, camera {camera:?} {camera_format:?}");
                s.mic_state = Some(mic);
                s.camera_state = Some(camera);
                s.camera_format = camera_format;
            }
            Event::CameraKeyframe => s.camera_key = true,
            Event::WakeInfo(adapters) => println!("wake: {adapters:?}"),
            Event::DisplayVideo { display, header, data } => {
                if display == 1 {
                    s.extra_frames += 1;
                    if !s.extra_sizes.contains(&(header.width, header.height)) {
                        s.extra_sizes.push((header.width, header.height));
                    }
                    match extra_decoder.lock().unwrap().decode(&data) {
                        Ok(Some(_)) => s.extra_decoded += 1,
                        Ok(None) => {}
                        Err(_) => s.extra_errors += 1,
                    }
                }
            }
            Event::HostInfo(h) => {
                if s.desktops.last() != Some(&h.desktop) {
                    println!("desktop: {:?}", h.desktop);
                    s.desktops.push(h.desktop);
                }
            }
        }
    });
    let handle = client::spawn(rt.handle(), cfg, events);

    // Wait to connect.
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let s = seen.lock().unwrap();
        if s.connected {
            break;
        }
        if let Some((code, msg)) = &s.disconnected {
            bail!("failed to connect: {code} {}", msg.clone().unwrap_or_default());
        }
        if s.need_password && password.is_none() {
            bail!("the PC asks for a password; pass --password");
        }
        if t0.elapsed() > Duration::from_secs(30) {
            bail!("timed out connecting");
        }
    }
    let connect_ms = t0.elapsed().as_millis();
    if let Some(k) = seen.lock().unwrap().host_key.clone() {
        if pinned.is_none() {
            std::fs::write(&pin_path, &k)?;
        }
    }

    // A second monitor, to the right of the first, as "Use all monitors" asks for.
    let extra_display = size_arg(&args, "--extra-display");
    if let Some((w, h)) = extra_display {
        let main_w = cfg_resolution.map(|r| r.0).unwrap_or(1280) as i32;
        handle.send(Cmd::Msg(Msg::ConfigureExtraDisplays {
            displays: vec![DisplaySpec { width: w, height: h, scale_percent: 100, x: main_w, y: 0, hz: 60 }],
        }));
        let h2 = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            for (i, &(x, y)) in [(16384u16, 16384u16), (49152, 49152)].iter().enumerate() {
                h2.send(Cmd::InputOn { display: 1, event: InputEvent::MouseMove { x, y, seq: i as u16 + 1 }, lossy: true });
                h2.send(Cmd::InputOn { display: 1, event: InputEvent::MouseButton { button: MouseButton::Left, down: true, x, y }, lossy: false });
                h2.send(Cmd::InputOn { display: 1, event: InputEvent::MouseButton { button: MouseButton::Left, down: false, x, y }, lossy: false });
            }
        });
    }

    // The Mac's microphone and camera: a tone and a test picture, sent while the PC uses them.
    let devices = args.iter().any(|a| a == "--devices");
    let devices_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if devices {
        handle.send(Cmd::Msg(Msg::OfferDevices { mic: true, camera: true }));
        let (h2, s3, stop) = (handle.clone(), seen.clone(), devices_stop.clone());
        std::thread::spawn(move || send_devices(h2, s3, stop));
    }

    if let Some(secret) = arg(&args, "--unlock") {
        let desktop = || seen.lock().unwrap().desktops.last().copied();
        if !matches!(desktop(), Some(DesktopState::Locked | DesktopState::Secure)) {
            bail!("RESULT: FAILED (the PC is not locked: {:?})", desktop());
        }
        handle.send(Cmd::Msg(Msg::Unlock { secret }));
        let t = Instant::now();
        // Snapshots along the way show what the PC displayed.
        let mut shots = vec![1500u128, 3000, 6000, 12000];
        while desktop() != Some(DesktopState::Normal) {
            if let (Some(path), Some(&at)) = (&save_frame, shots.first()) {
                if t.elapsed().as_millis() >= at {
                    shots.remove(0);
                    if let Some((w, h, rgb)) = &seen.lock().unwrap().last_rgb {
                        let _ = write_bmp(&path.replace(".bmp", &format!("-{at}ms.bmp")), *w, *h, rgb);
                    }
                }
            }
            if t.elapsed() > Duration::from_secs(30) {
                bail!("RESULT: FAILED (still {:?} 30 s after unlocking)", desktop());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        println!("unlocked in {} ms", t.elapsed().as_millis());
    }

    // A size the picture must reach: at the start, or after --resize.
    let wait_size = |want: (u32, u32), label: &str| -> Result<()> {
        let t = Instant::now();
        loop {
            if seen.lock().unwrap().sizes.last() == Some(&(want.0 as u16, want.1 as u16)) {
                println!("{label}: {}x{} after {} ms", want.0, want.1, t.elapsed().as_millis());
                // Let the encoder refine the still picture before a snapshot.
                std::thread::sleep(Duration::from_millis(2500));
                if let (Some(path), Some((w, h, rgb))) = (&save_frame, &seen.lock().unwrap().last_rgb) {
                    let _ = write_bmp(&path.replace(".bmp", &format!("-{label}.bmp")), *w, *h, rgb);
                }
                return Ok(());
            }
            if t.elapsed() > Duration::from_secs(25) {
                bail!("RESULT: FAILED ({label}: picture is {:?}, wanted {want:?})", seen.lock().unwrap().sizes);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    if let Some(want) = size_arg(&args, "--resolution") {
        wait_size(want, "fitted")?;
    }
    if let Some((width, height)) = size_arg(&args, "--resize") {
        handle.send(Cmd::Msg(Msg::SetResolution { id: 0, width, height }));
        wait_size((width, height), "resized")?;
    }

    // --probe N: input to picture. Press a key on a still screen and time the
    // first frame that comes back, N times. By default the Windows key (Start
    // opens, Esc closes it); --probe-key/--probe-undo take other scancodes in
    // hex, e.g. 1e/0e to type "a" into a focused window and erase it.
    if let Some(n) = arg(&args, "--probe").and_then(|s| s.parse::<u32>().ok()) {
        let hex = |name: &str, default: u16| arg(&args, name).and_then(|s| u16::from_str_radix(&s, 16).ok()).unwrap_or(default);
        let (key, undo) = (hex("--probe-key", 0x15B), hex("--probe-undo", 0x01));
        let quiet = |ms: u64| {
            let t = Instant::now();
            while seen.lock().unwrap().last_frame.is_some_and(|l| l.elapsed() < Duration::from_millis(ms)) {
                if t.elapsed() > Duration::from_secs(10) {
                    println!("probe: the picture did not settle");
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let tap = |sc: u16| {
            handle.send(Cmd::Input(InputEvent::Key { scancode: sc, down: true }));
            handle.send(Cmd::Input(InputEvent::Key { scancode: sc, down: false }));
        };
        // --probe-click X,Y (0..1 of the screen) focuses a window first.
        if let Some((x, y)) = arg(&args, "--probe-click").and_then(|s| {
            let v: Vec<f32> = s.split(',').filter_map(|p| p.parse().ok()).collect();
            (v.len() == 2).then(|| ((v[0] * 65535.0) as u16, (v[1] * 65535.0) as u16))
        }) {
            handle.send(Cmd::Input(InputEvent::MouseMove { x, y, seq: 0 }));
            handle.send(Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down: true, x, y }));
            handle.send(Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down: false, x, y }));
        }
        let mut times = Vec::new();
        for _ in 0..n {
            quiet(1500);
            let before = seen.lock().unwrap().frames;
            let t = Instant::now();
            tap(key);
            loop {
                if seen.lock().unwrap().frames > before {
                    times.push(t.elapsed().as_secs_f32() * 1000.0);
                    break;
                }
                if t.elapsed() > Duration::from_secs(3) {
                    println!("probe: no change on the PC within 3 s");
                    break;
                }
                std::thread::sleep(Duration::from_micros(500));
            }
            quiet(1500);
            tap(undo);
        }
        quiet(1500);
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if times.is_empty() {
            bail!("RESULT: FAILED (no picture came back after input)");
        }
        let rtt = seen.lock().unwrap().rtt_ms;
        println!(
            "probe: input to picture over {} presses: min {:.1} ms, median {:.1} ms, max {:.1} ms; network round trip {rtt:.1} ms",
            times.len(),
            times[0],
            times[times.len() / 2],
            times[times.len() - 1]
        );
    }

    // --scroll-test S: scroll a long document for S seconds and count the
    // frames that come back: the frame rate in motion.
    if let Some(secs) = arg(&args, "--scroll-test").and_then(|s| s.parse::<f32>().ok()) {
        if let Some((x, y)) = arg(&args, "--probe-click").and_then(|s| {
            let v: Vec<f32> = s.split(',').filter_map(|p| p.parse().ok()).collect();
            (v.len() == 2).then(|| ((v[0] * 65535.0) as u16, (v[1] * 65535.0) as u16))
        }) {
            handle.send(Cmd::Input(InputEvent::MouseMove { x, y, seq: 0 }));
            handle.send(Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down: true, x, y }));
            handle.send(Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down: false, x, y }));
        }
        std::thread::sleep(Duration::from_millis(800));
        let before = {
            let mut s = seen.lock().unwrap();
            s.arrivals.clear();
            s.record = true;
            s.frames
        };
        let t = Instant::now();
        let mut notch = 0u32;
        while t.elapsed().as_secs_f32() < secs {
            // A notch every 4 ms, faster than any screen refreshes; down for a
            // second, then back up.
            let down = (notch / 250) % 2 == 0;
            handle.send(Cmd::Input(InputEvent::Wheel { dx: 0, dy: if down { -120 } else { 120 } }));
            notch += 1;
            std::thread::sleep(Duration::from_millis(4));
        }
        let took = t.elapsed().as_secs_f32();
        let (frames, arrivals) = {
            let mut s = seen.lock().unwrap();
            s.record = false;
            (s.frames - before, std::mem::take(&mut s.arrivals))
        };
        // Gaps between frames while the picture kept moving (from half a second
        // in: the first scroll takes a round trip to show): a hitch is a gap of
        // more than three frame times (and at least 50 ms).
        let arrivals: Vec<Instant> = arrivals.into_iter().filter(|a| *a > t + Duration::from_millis(500)).collect();
        let mut gaps: Vec<f32> = arrivals.windows(2).map(|w| (w[1] - w[0]).as_secs_f32() * 1000.0).collect();
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pick = |q: f32| gaps.get(((gaps.len() as f32 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
        let median = pick(0.5);
        let hitches = gaps.iter().filter(|&&g| g > (median * 3.0).max(50.0)).count();
        // Where the three longest gaps fell, in seconds from the first frame.
        let mut at: Vec<(f32, f32)> = arrivals
            .windows(2)
            .map(|w| ((w[1] - w[0]).as_secs_f32() * 1000.0, (w[0] - arrivals[0]).as_secs_f32()))
            .collect();
        at.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        let worst: Vec<String> = at.iter().take(3).map(|(g, t)| format!("{g:.0} ms at {t:.2} s")).collect();
        println!(
            "gaps: median {median:.1} ms, p99 {:.1} ms, longest {:.1} ms, hitches {hitches} (worst: {})",
            pick(0.99),
            gaps.last().copied().unwrap_or(0.0),
            worst.join(", ")
        );
        std::thread::sleep(Duration::from_millis(1100));
        let during: Vec<(f32, f32)> = seen.lock().unwrap().host_hist.iter().filter(|h| h.0 > t + Duration::from_millis(900)).map(|h| (h.1, h.2)).collect();
        let host_fps = during.iter().map(|h| h.0).fold(0.0f32, f32::max);
        let encode = during.iter().map(|h| h.1).sum::<f32>() / during.len().max(1) as f32;
        println!(
            "scroll: {frames} frames in {took:.1} s ({:.0} fps); host up to {host_fps:.0} fps, encode {encode:.1} ms",
            frames as f32 / took
        );
    }

    // Drive some input and the clipboard.
    std::thread::sleep(Duration::from_millis(500));
    for i in 0..30u16 {
        handle.send(Cmd::InputLossy(InputEvent::MouseMove { x: 10_000 + i * 1000, y: 30_000, seq: i }));
        std::thread::sleep(Duration::from_millis(16));
    }
    handle.send(Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down: true, x: 40_000, y: 30_000 }));
    handle.send(Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down: false, x: 40_000, y: 30_000 }));
    // Type "hello glide " a few times so a real desktop has something to send.
    for _ in 0..3 {
        for sc in [0x23u16, 0x12, 0x26, 0x26, 0x18, 0x39, 0x22, 0x26, 0x17, 0x20, 0x12, 0x39] {
            handle.send(Cmd::Input(InputEvent::Key { scancode: sc, down: true }));
            handle.send(Cmd::Input(InputEvent::Key { scancode: sc, down: false }));
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    let clip = format!("glide test {}", rand_word());
    let item = match size_arg(&args, "--clip-image") {
        Some((w, h)) => {
            let png = test_picture(w, h)?;
            println!("sent clipboard image: {w}x{h}, {} bytes", png.len());
            ClipItem { kind: ClipKind::Png, data: png }
        }
        None => ClipItem { kind: ClipKind::Text, data: clip.clone().into_bytes() },
    };
    handle.send(Cmd::Msg(Msg::Clipboard { items: vec![item] }));

    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if seen.lock().unwrap().disconnected.is_some() {
            break;
        }
    }
    handle.send(Cmd::Disconnect);
    std::thread::sleep(Duration::from_millis(300));

    let s = seen.lock().unwrap();
    let mut lat = s.latencies.clone();
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f32| if lat.is_empty() { -1.0 } else { lat[((lat.len() - 1) as f32 * p) as usize] };
    println!(
        "summary: connect {connect_ms} ms, frames {} (decoded {}, keyframes {}, errors {}), sizes {:?}, path {}, cursor {}, latency p50 {:.1} ms p95 {:.1} ms",
        s.frames,
        s.decoded,
        s.keyframes,
        s.decode_errors,
        s.sizes,
        s.path,
        s.cursor,
        pct(0.5),
        pct(0.95)
    );
    if let Some(st) = &s.last_stats {
        println!("stats: {st}");
    }
    println!("desktop states: {:?}", s.desktops);
    println!("clipboard echo: {:?}", s.clipboard);
    if let (Some(path), Some((w, h, rgb))) = (&save_frame, &s.last_rgb) {
        write_bmp(path, *w, *h, rgb)?;
        println!("saved last frame to {path}");
    }
    println!("audio: {} packets, {} ms, energy {:.1}", s.audio_packets, s.audio_frames / 48, s.audio_energy);
    if devices {
        devices_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        println!("devices: sent {} microphone packets, {} camera frames", s.mic_sent, s.camera_sent);
    }
    let mut fail = Vec::new();
    if devices && (s.mic_state != Some(DeviceState::InUse) || s.camera_state != Some(DeviceState::InUse) || s.mic_sent < 50 || s.camera_sent < 10) {
        fail.push("microphone or camera not used");
    }
    if extra_display.is_some() {
        println!(
            "extra display: {} frames, {} decoded, {} errors, sizes {:?}",
            s.extra_frames, s.extra_decoded, s.extra_errors, s.extra_sizes
        );
        if s.extra_decoded < 5 || s.extra_errors > 0 {
            fail.push("extra display not shown");
        }
    }
    let min_frames: u32 = arg(&args, "--min-frames").and_then(|s| s.parse().ok()).unwrap_or(10);
    if s.frames < min_frames {
        fail.push("too few frames");
    }
    if s.decoded == 0 || s.decode_errors > 0 {
        fail.push("decode problems");
    }
    if s.clipboard.as_deref() != Some(&format!("remote: {clip}")) && args.iter().any(|a| a == "--expect-echo") {
        fail.push("clipboard echo missing");
    }
    if args.iter().any(|a| a == "--expect-audio") && (s.audio_packets < 50 || s.audio_energy < 1.0) {
        fail.push("no audio");
    }
    if let Some((code, _)) = &s.disconnected {
        if code != "closed" {
            fail.push("unexpected disconnect");
        }
    }
    if fail.is_empty() {
        println!("RESULT: OK");
        Ok(())
    } else {
        bail!("RESULT: FAILED ({})", fail.join(", "))
    }
}

/// 24-bit BMP, bottom-up rows padded to 4 bytes.
fn write_bmp(path: &str, w: usize, h: usize, rgb: &[u8]) -> Result<()> {
    let row = (w * 3 + 3) & !3;
    let size = 54 + row * h;
    let mut b = Vec::with_capacity(size);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(size as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&54u32.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(h as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(&[0u8; 24]);
    for y in (0..h).rev() {
        let start = b.len();
        for px in rgb[y * w * 3..(y + 1) * w * 3].chunks_exact(3) {
            b.extend_from_slice(&[px[2], px[1], px[0]]);
        }
        b.resize(start + row, 0);
    }
    std::fs::write(path, b)?;
    Ok(())
}

/// A picture the size of a screenshot: smooth colours with noise in blue, so
/// it compresses about as well as a real one. 144 dpi, as on a Retina Mac.
fn test_picture(w: u32, h: u32) -> Result<Vec<u8>> {
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    for y in 0..h {
        for x in 0..w {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            rgb.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, seed as u8]);
        }
    }
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.set_pixel_dims(Some(png::PixelDimensions { xppu: 5669, yppu: 5669, unit: png::Unit::Meter }));
    let mut writer = e.write_header()?;
    writer.write_image_data(&rgb)?;
    writer.finish()?;
    Ok(out)
}

/// A PNG's size, from its header.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    let reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().ok()?;
    Some((reader.info().width, reader.info().height))
}

fn rand_word() -> String {
    let n = now_us() ^ (std::process::id() as u64) << 20;
    format!("{:x}", n & 0xffffff)
}

