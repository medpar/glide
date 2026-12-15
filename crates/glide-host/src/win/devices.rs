//! The Mac's microphone and camera on Windows (1.3.0). Runs in the agent.
//!
//! Microphone: Glide bundles a Microsoft-attestation-signed virtual audio
//! cable (UnitraMic, MIT licence; see win/vaudio.rs) and also supports
//! VB-CABLE or Virtual Audio Cable when already installed. The Mac's
//! microphone is played into the cable's render end and apps record from its
//! capture end, which Glide makes the default microphone while the Mac is
//! connected, and gives back afterwards.
//!
//! Camera: a Windows 11 virtual camera, "Glide Camera", whose media source
//! (crates/glide-camera) runs in Frame Server. glide.exe carries that DLL and
//! registers it (`glide.exe --camera install`, a separate process so a
//! failure there can't take the agent down). The agent decodes the Mac's
//! camera and leaves the pictures in shared memory for it.
//!
//! The Mac only switches its microphone and camera on while an app on the
//! PC uses them, so its privacy lights mean what they say, and AirPods keep
//! their better sound until a call starts. A short hold-over window keeps
//! devices awake across brief transitions (like Teams moving from a meeting
//! lobby into the call) so AirPods never bounce Bluetooth profiles mid-join.

use super::engine::Emit;
use super::pipe::SecurityAttrs;
use crate::devices::{CameraDecoder, KeyRequests, Report};
use crate::engine::{AgentCmd, AgentEvent};
use anyhow::{Context, Result, anyhow, bail};
use glide_core::audio::{CHANNELS, Decoder, JitterBuffer, SAMPLE_RATE};
use glide_core::{CameraFormat, DeviceState};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR};

#[path = "../../../glide-camera/src/ring.rs"]
mod ring;

enum DevCmd {
    Offer { mic: bool, camera: bool },
    Mic { seq: u32, data: Vec<u8> },
    Camera { key: bool, data: Vec<u8> },
    Stop(Sender<()>),
}

static MANAGER: Mutex<Option<Sender<DevCmd>>> = Mutex::new(None);

/// Takes the device commands; false for any other command.
pub fn handle(cmd: &mut Option<AgentCmd>, emit: &Emit) -> bool {
    let dc = match cmd.take() {
        Some(AgentCmd::OfferDevices { mic, camera }) => DevCmd::Offer { mic, camera },
        Some(AgentCmd::Mic { seq, data }) => DevCmd::Mic { seq, data },
        Some(AgentCmd::Camera { key, data }) => DevCmd::Camera { key, data },
        other => {
            *cmd = other;
            return false;
        }
    };
    let mut m = MANAGER.lock().unwrap_or_else(|p| p.into_inner());
    if m.is_none() {
        let (tx, rx) = channel();
        let emit = emit.clone();
        if std::thread::Builder::new().name("devices".into()).spawn(move || manager(rx, emit)).is_err() {
            return true;
        }
        *m = Some(tx);
    }
    if let Some(tx) = m.as_ref() {
        let _ = tx.send(dc);
    }
    true
}

/// Gives the PC its own microphone back. Called before the agent exits.
pub fn stop() {
    let tx = MANAGER.lock().unwrap_or_else(|p| p.into_inner()).take();
    match tx {
        Some(tx) => {
            let (done_tx, done_rx) = channel();
            if tx.send(DevCmd::Stop(done_tx)).is_ok() {
                let _ = done_rx.recv_timeout(Duration::from_secs(3));
            }
        }
        None => {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            restore_defaults();
        }
    }
}

fn manager(rx: Receiver<DevCmd>, emit: Emit) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    // Defaults left switched by an agent that crashed.
    restore_defaults();
    let not_offered = || DeviceState::Unavailable("Not offered".into());
    let mut offered = (false, false);
    let mut mic: Option<MicOut> = None;
    let mut mic_state = not_offered();
    let mut mic_retry_at: Option<Instant> = None;
    let mut mic_retry_delay = Duration::from_millis(500);
    let mut mic_active_until: Option<Instant> = None;
    let mut camera: Option<CameraOut> = None;
    let mut camera_state = not_offered();
    let mut camera_active_until: Option<Instant> = None;
    let mut last_camera_format: Option<CameraFormat> = None;
    let mut setup: Option<Receiver<Result<(), String>>> = None;
    let mut reported: Option<Report> = None;
    let mut mic_tick = Instant::now() - Duration::from_secs(1);
    let mut cam_tick = Instant::now() - Duration::from_secs(1);
    let mut camera_was_used = false;
    // Keep mic & camera active briefly across app transitions (e.g. Teams
    // lobby → live call) so AirPods don't bounce HFP ↔ A2DP mid-join.
    const HOLD_GRACE: Duration = Duration::from_secs(3);
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(DevCmd::Offer { mic: m, camera: c }) => {
                if m && !offered.0 {
                    mic_retry_at = Some(Instant::now());
                    mic_retry_delay = Duration::from_millis(500);
                } else if !m && offered.0 {
                    mic = None;
                    restore_defaults();
                    mic_state = not_offered();
                    mic_retry_at = None;
                    mic_active_until = None;
                }
                if c && !offered.1 {
                    camera_state = DeviceState::Unavailable("Setting up Glide Camera…".into());
                    setup = Some(start_camera_setup());
                } else if !c && offered.1 {
                    camera = None;
                    setup = None;
                    camera_state = not_offered();
                    camera_active_until = None;
                    last_camera_format = None;
                }
                offered = (m, c);
                mic_tick = Instant::now() - Duration::from_secs(1);
                cam_tick = Instant::now() - Duration::from_secs(1);
            }
            Ok(DevCmd::Mic { seq, data }) => {
                if let Some(m) = &mic {
                    let _ = m.tx.try_send((seq, data));
                }
            }
            Ok(DevCmd::Camera { key, data }) => {
                if let Some(c) = &camera {
                    match c.tx.try_send((key, data)) {
                        Ok(()) => {}
                        // The decoder fell behind: skip to the next keyframe.
                        Err(TrySendError::Full(_)) => c.skip.store(true, Ordering::Relaxed),
                        Err(TrySendError::Disconnected(_)) => {}
                    }
                }
            }
            Ok(DevCmd::Stop(done)) => {
                drop(mic.take());
                restore_defaults();
                drop(camera.take());
                let _ = done.send(());
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                drop(mic.take());
                restore_defaults();
                return;
            }
        }
        if let Some(r) = setup.as_ref().and_then(|s| s.try_recv().ok()) {
            setup = None;
            match r.and_then(|()| CameraOut::start(emit.clone()).map_err(|e| format!("{e:#}"))) {
                Ok(c) => {
                    info!("Glide Camera ready");
                    camera = Some(c);
                    camera_state = DeviceState::Ready;
                }
                Err(e) => {
                    warn!("camera: {e}");
                    camera_state = DeviceState::Unavailable(e);
                }
            }
            cam_tick = Instant::now() - Duration::from_secs(1);
        }
        let now = Instant::now();
        let check_mic = mic_tick.elapsed() >= Duration::from_millis(120);
        let check_cam = cam_tick.elapsed() >= Duration::from_millis(50);
        if !check_mic && !check_cam {
            continue;
        }
        // Microphone: (re)start while offered; report whether an app records.
        if check_mic {
            mic_tick = now;
            if offered.0 {
                if mic.as_ref().is_some_and(|m| m.ended.load(Ordering::Relaxed)) {
                    mic = None;
                    mic_retry_at = Some(now + mic_retry_delay);
                    mic_retry_delay = (mic_retry_delay * 2).min(Duration::from_secs(5));
                }
                if mic.is_none() && mic_retry_at.is_some_and(|t| now >= t) {
                    mic_retry_at = Some(now + mic_retry_delay);
                    mic_retry_delay = (mic_retry_delay * 2).min(Duration::from_secs(5));
                    match MicOut::start() {
                        Ok(m) => {
                            mic = Some(m);
                            mic_retry_at = None;
                            mic_retry_delay = Duration::from_millis(500);
                        }
                        Err(e) => {
                            let msg = format!("{e:#}");
                            if DeviceState::Unavailable(msg.clone()) != mic_state {
                                warn!("microphone: {msg}");
                            }
                            mic_state = DeviceState::Unavailable(msg);
                        }
                    }
                }
                if let Some(m) = &mic {
                    if capture_in_use(&m.cable.capture_id) {
                        mic_active_until = Some(now + HOLD_GRACE);
                        mic_state = DeviceState::InUse;
                    } else if mic_active_until.is_some_and(|u| now < u) {
                        mic_state = DeviceState::InUse;
                    } else {
                        mic_active_until = None;
                        mic_state = DeviceState::Ready;
                    }
                }
            }
        }
        // Camera: report whether an app takes pictures, and at what size.
        if check_cam {
            cam_tick = now;
            if let Some(c) = &camera {
                match c.ring.ring.demand(unsafe { GetTickCount64() }) {
                    Some((w, h, fps)) => {
                        let fmt = CameraFormat {
                            width: w.min(u16::MAX as u32) as u16,
                            height: h.min(u16::MAX as u32) as u16,
                            fps: fps.clamp(1, 60) as u8,
                        };
                        camera_state = DeviceState::InUse;
                        last_camera_format = Some(fmt);
                        camera_active_until = Some(now + HOLD_GRACE);
                        if !camera_was_used {
                            emit(AgentEvent::CameraKeyframe);
                        }
                        camera_was_used = true;
                    }
                    None if camera_active_until.is_some_and(|u| now < u) => {
                        camera_state = DeviceState::InUse;
                    }
                    None => {
                        camera_state = DeviceState::Ready;
                        camera_active_until = None;
                        last_camera_format = None;
                        camera_was_used = false;
                    }
                }
            }
        }
        let camera_format = if camera_state == DeviceState::InUse { last_camera_format } else { None };
        // Don't emit a transient "Setting up…" Unavailable state while camera
        // registration is still running (otherwise the Mac shows an error alert).
        let report_camera = if setup.is_some() { DeviceState::Ready } else { camera_state.clone() };
        let report = Report { mic: mic_state.clone(), camera: report_camera, camera_format };
        if reported.as_ref() != Some(&report) {
            info!("devices: microphone {:?}, camera {:?} {:?}", report.mic, report.camera, report.camera_format);
            emit(AgentEvent::Devices { mic: report.mic.clone(), camera: report.camera.clone(), camera_format: report.camera_format });
            reported = Some(report);
        }
    }
}

// ---------------------------------------------------------------- microphone

/// A virtual audio cable: what is played into `render_id` can be recorded
/// from `capture_id`.
#[derive(Clone, Debug)]
struct Cable {
    render_id: String,
    capture_id: String,
    name: String,
}

unsafe fn id_of(device: &IMMDevice) -> String {
    unsafe {
        match device.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

pub(super) unsafe fn name_of(device: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(value) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        value.to_string()
    }
}

/// Active endpoints of one direction: (id, name).
pub(super) unsafe fn endpoints(devices: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(list) = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..list.GetCount().unwrap_or(0) {
            if let Ok(d) = list.Item(i) {
                out.push((id_of(&d), name_of(&d)));
            }
        }
    }
    out
}

/// Whether a render endpoint belongs to a virtual microphone cable (must never
/// be used as the PC's default speaker or captured by WASAPI loopback).
pub(super) fn is_cable_render(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("unitra")
        || (lower.contains("cable") && lower.contains("input"))
        || lower.contains("virtual audio cable")
}

/// The installed virtual audio cable: VB-CABLE first if explicitly installed,
/// otherwise Glide's bundled Unitra cable, otherwise Virtual Audio Cable.
fn find_cable(render: &[(String, String)], capture: &[(String, String)]) -> Option<Cable> {
    let find = |name: &str| capture.iter().find(|(_, n)| n.eq_ignore_ascii_case(name));
    let mut found: Vec<(u8, Cable)> = Vec::new();
    for (rid, rname) in render {
        let rlow = rname.to_ascii_lowercase();
        let pair = if rname.contains("CABLE") && rname.contains("Input") {
            find(&rname.replacen("Input", "Output", 1)).map(|c| (0, c))
        } else if rlow.contains("unitra") {
            // Windows names the endpoints "Speakers (Unitra Virtual Audio Cable)"
            // and "Microphone Array (Unitra Virtual Audio Cable)" (or "Unitra Speaker" / "Unitra Microphone").
            capture.iter().find(|(_, n)| n.to_ascii_lowercase().contains("unitra")).map(|c| (1, c))
        } else if rname.contains("Virtual Audio Cable") {
            find(rname).map(|c| (2, c))
        } else {
            None
        };
        if let Some((rank, (cid, cname))) = pair {
            found.push((rank, Cable { render_id: rid.clone(), capture_id: cid.clone(), name: cname.clone() }));
        }
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().next().map(|(_, c)| c)
}

const NO_CABLE: &str = "The virtual microphone driver couldn't be installed on this PC (you can also install VB-CABLE from vb-audio.com/Cable)";

struct MicOut {
    tx: SyncSender<(u32, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    cable: Cable,
}

impl MicOut {
    fn start() -> Result<MicOut> {
        let devices: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let (mut render, mut capture) = unsafe { (endpoints(&devices, eRender), endpoints(&devices, eCapture)) };
        let cable = match find_cable(&render, &capture) {
            Some(c) => c,
            None => {
                // Install Glide's bundled Microsoft-signed virtual audio cable on demand.
                match super::vaudio::install() {
                    Ok(true) => {
                        let deadline = Instant::now() + Duration::from_secs(4);
                        loop {
                            unsafe {
                                render = endpoints(&devices, eRender);
                                capture = endpoints(&devices, eCapture);
                            }
                            if let Some(c) = find_cable(&render, &capture) {
                                break c;
                            }
                            if Instant::now() >= deadline {
                                bail!(NO_CABLE);
                            }
                            std::thread::sleep(Duration::from_millis(150));
                        }
                    }
                    Ok(false) => bail!(NO_CABLE),
                    Err(e) => {
                        warn!("virtual audio install: {e:#}");
                        bail!(NO_CABLE);
                    }
                }
            }
        };
        info!("microphone: playing the Mac's microphone into {}", cable.name);
        make_default_microphone(&devices, &cable, &render);
        let (tx, rx) = sync_channel::<(u32, Vec<u8>)>(64);
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let (s, e, id) = (stop.clone(), ended.clone(), cable.render_id.clone());
        std::thread::Builder::new().name("mic".into()).spawn(move || {
            let mut mm_task = 0u32;
            let mm = unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut mm_task).ok()
            };
            if let Err(err) = unsafe { play(&id, &rx, &s) } {
                warn!("microphone playback: {err:#}");
            }
            if let Some(h) = mm {
                unsafe {
                    let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(h);
                }
            }
            e.store(true, Ordering::Relaxed);
        })?;
        Ok(MicOut { tx, stop, ended, cable })
    }
}

impl Drop for MicOut {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Plays the Mac's microphone into the cable until stopped.
unsafe fn play(render_id: &str, rx: &Receiver<(u32, Vec<u8>)>, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDevice(&HSTRING::from(render_id))?;
        let format = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let mut client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        // 20 ms shared-mode buffer halves WASAPI output latency vs 40 ms; fall
        // back to 40 ms if a third-party cable requires a larger buffer.
        if client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &format, None).is_err() {
            client = device.Activate(CLSCTX_ALL, None)?;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &format, None)
                .context("open the cable")?;
        }
        let event = CreateEventW(None, false, false, PCWSTR::null())?;
        let _event = Handle(event);
        client.SetEventHandle(event)?;
        let render: IAudioRenderClient = client.GetService()?;
        let frames = client.GetBufferSize()? as usize;
        // Pre-fill initial buffer with silence before Start() (WASAPI requirement).
        if let Ok(init_buf) = render.GetBuffer(frames as u32) {
            std::ptr::write_bytes(init_buf, 0, frames * 8);
            let _ = render.ReleaseBuffer(frames as u32, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
        }
        let mut dec = Decoder::new().ok_or_else(|| anyhow!("no Opus decoder"))?;
        let mut jitter = JitterBuffer::new();
        let mut pcm = Vec::with_capacity(4096);
        let (mut left, mut right) = (vec![0f32; frames], vec![0f32; frames]);
        client.Start()?;
        let mut packets = 0u64;
        let mut logged = Instant::now();
        let result = loop {
            if stop.load(Ordering::Relaxed) {
                break Ok(());
            }
            let _ = WaitForSingleObject(event, 20);
            while let Ok((seq, data)) = rx.try_recv() {
                pcm.clear();
                if dec.decode(seq, &data, &mut pcm) {
                    if !pcm.is_empty() {
                        jitter.push(&pcm);
                    }
                    packets += 1;
                }
            }
            pcm.clear();
            if dec.flush_overdue(&mut pcm) && !pcm.is_empty() {
                jitter.push(&pcm);
            }
            let padding = match client.GetCurrentPadding() {
                Ok(p) => p as usize,
                Err(e) => break Err(e.into()),
            };
            let free = frames.saturating_sub(padding);
            if free == 0 {
                continue;
            }
            let buf = match render.GetBuffer(free as u32) {
                Ok(b) => b as *mut f32,
                Err(e) => break Err(e.into()),
            };
            jitter.pull(&mut left[..free], &mut right[..free]);
            let out = std::slice::from_raw_parts_mut(buf, free * 2);
            for i in 0..free {
                out[i * 2] = left[i];
                out[i * 2 + 1] = right[i];
            }
            if let Err(e) = render.ReleaseBuffer(free as u32, 0) {
                break Err(e.into());
            }
            if logged.elapsed() > Duration::from_secs(60) && packets > 0 {
                logged = Instant::now();
                info!(
                    "microphone: {packets} packets, {} underruns, {} reordered, {} concealed, {:.0} ms buffered",
                    jitter.underruns,
                    dec.reordered,
                    dec.concealed,
                    jitter.buffered_ms()
                );
            }
        };
        let _ = client.Stop();
        result
    }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Whether an app is recording from the cable.
fn capture_in_use(capture_id: &str) -> bool {
    unsafe {
        let Ok(devices) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return false };
        let Ok(device) = devices.GetDevice(&HSTRING::from(capture_id)) else { return false };
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return false };
        let Ok(sessions) = manager.GetSessionEnumerator() else { return false };
        for i in 0..sessions.GetCount().unwrap_or(0) {
            if let Ok(s) = sessions.GetSession(i) {
                if s.GetState().is_ok_and(|st| st == AudioSessionStateActive) {
                    return true;
                }
            }
        }
        false
    }
}

/// IPolicyConfig: how Windows' own Sound settings change the default
/// devices. Not in the SDK, but unchanged since Windows 7.
const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

pub(super) fn set_default(id: &str, roles: &[ERole]) -> Result<()> {
    unsafe {
        let unknown: IUnknown = CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL)?;
        let mut raw: *mut c_void = std::ptr::null_mut();
        unknown.query(&IID_POLICY_CONFIG, &mut raw).ok()?;
        if raw.is_null() {
            bail!("no policy config");
        }
        let vtbl = *(raw as *const *const usize);
        type SetDefaultEndpoint = unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT;
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        let set: SetDefaultEndpoint = std::mem::transmute(*vtbl.add(13));
        let release: Release = std::mem::transmute(*vtbl.add(2));
        let wide = HSTRING::from(id);
        let mut result = Ok(());
        for &role in roles {
            if let Err(e) = set(raw, PCWSTR(wide.as_ptr()), role).ok() {
                result = Err(e.into());
            }
        }
        release(raw);
        result
    }
}

fn saved_defaults_path() -> PathBuf {
    super::data_dir().join("microphone-defaults.txt")
}

pub(super) fn default_id(devices: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) -> Option<String> {
    unsafe { devices.GetDefaultAudioEndpoint(flow, role).ok().map(|d| id_of(&d)) }
}

/// Makes the cable the default microphone, remembering the PC's own, and
/// keeps the cable from being the default speaker (for either console or
/// communications — otherwise Teams' audio would loop back into the call!).
fn make_default_microphone(devices: &IMMDeviceEnumerator, cable: &Cable, render: &[(String, String)]) {
    let real_speaker = render.iter().find(|(id, name)| *id != cable.render_id && !is_cable_render(name));
    let name_of_id = |id: Option<&str>| -> Option<&str> {
        let id = id?;
        render.iter().find(|(i, _)| i == id).map(|(_, n)| n.as_str())
    };
    for (role, roles) in [
        (eConsole, &[eConsole, eMultimedia][..]),
        (eCommunications, &[eCommunications][..]),
    ] {
        let cur = default_id(devices, eRender, role);
        let is_cable = cur.as_deref() == Some(&cable.render_id) || name_of_id(cur.as_deref()).is_some_and(is_cable_render);
        if is_cable {
            if let Some((id, name)) = real_speaker {
                info!("microphone: {name} is the default speaker again, not the cable");
                let _ = set_default(id, roles);
            }
        }
    }
    let console = default_id(devices, eCapture, eConsole);
    let comms = default_id(devices, eCapture, eCommunications);
    let path = saved_defaults_path();
    if !path.exists() && (console.as_deref() != Some(&cable.capture_id) || comms.as_deref() != Some(&cable.capture_id)) {
        let saved = format!("{}\n{}\n", console.unwrap_or_default(), comms.unwrap_or_default());
        let _ = std::fs::create_dir_all(super::data_dir());
        let _ = std::fs::write(&path, saved);
    }
    match set_default(&cable.capture_id, &[eConsole, eMultimedia, eCommunications]) {
        Ok(()) => info!("microphone: {} is the default microphone while the Mac is connected", cable.name),
        Err(e) => warn!("microphone: couldn't make {} the default microphone: {e:#}", cable.name),
    }
}

/// Gives back the default microphone saved by `make_default_microphone`.
fn restore_defaults() {
    let path = saved_defaults_path();
    let Ok(saved) = std::fs::read_to_string(&path) else { return };
    let mut lines = saved.lines();
    let (console, comms) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""));
    if !console.is_empty() {
        let _ = set_default(console, &[eConsole, eMultimedia]);
    }
    if !comms.is_empty() {
        let _ = set_default(comms, &[eCommunications]);
    }
    let _ = std::fs::remove_file(&path);
    info!("microphone: the PC's own microphone is the default again");
}

// ---------------------------------------------------------------- camera

/// The shared pictures, created here for Frame Server to read.
struct SharedRing {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    ring: ring::Ring,
}

unsafe impl Send for SharedRing {}
unsafe impl Sync for SharedRing {}

impl SharedRing {
    fn create() -> Result<SharedRing> {
        // SYSTEM and administrators, plus Frame Server (Local Service).
        let sa = SecurityAttrs::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;LS)")?;
        unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&sa.sa),
                PAGE_READWRITE,
                0,
                ring::TOTAL_BYTES as u32,
                &HSTRING::from(ring::NAME),
            )
            .context("camera shared memory")?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, ring::TOTAL_BYTES);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                bail!("camera shared memory: map failed");
            }
            let ring = ring::Ring::new(view.Value as *mut u8);
            ring.init();
            Ok(SharedRing { handle, view, ring })
        }
    }
}

impl Drop for SharedRing {
    fn drop(&mut self) {
        self.ring.mark_writer_stopped();
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

struct CameraOut {
    ring: Arc<SharedRing>,
    tx: SyncSender<(bool, Vec<u8>)>,
    skip: Arc<AtomicBool>,
}

impl CameraOut {
    fn start(emit: Emit) -> Result<CameraOut> {
        let ring = Arc::new(SharedRing::create()?);
        let (tx, rx) = sync_channel::<(bool, Vec<u8>)>(6);
        let skip = Arc::new(AtomicBool::new(false));
        let (r, s) = (ring.clone(), skip.clone());
        std::thread::Builder::new().name("camera".into()).spawn(move || decode_loop(rx, r, s, emit))?;
        Ok(CameraOut { ring, tx, skip })
    }
}

fn decode_loop(rx: Receiver<(bool, Vec<u8>)>, ring: Arc<SharedRing>, skip: Arc<AtomicBool>, emit: Emit) {
    let mut dec = match CameraDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            warn!("camera decoder: {e:#}");
            return;
        }
    };
    let mut keys = KeyRequests::new();
    let mut frames = 0u64;
    let mut logged = Instant::now();
    while let Ok((key, data)) = rx.recv() {
        if skip.swap(false, Ordering::Relaxed) {
            dec.need_key = true;
        }
        match dec.decode(&data, key) {
            Ok(Some((w, h, nv12))) => {
                let now = unsafe { GetTickCount64() };
                if !ring.ring.write(w, h, now, |dst| dst.copy_from_slice(nv12)) {
                    warn!("camera: {w}x{h} is too large");
                }
                frames += 1;
                if logged.elapsed() > Duration::from_secs(60) {
                    logged = Instant::now();
                    info!("camera: {frames} pictures, now {w}x{h}");
                }
            }
            Ok(None) => {}
            Err(e) => warn!("{e:#}"),
        }
        if dec.need_key && keys.allow() {
            emit(AgentEvent::CameraKeyframe);
        }
    }
}

/// Pre-registers Glide Camera at service start on Windows 11 so apps like
/// Teams already see it before the first Mac session connects.
pub fn prewarm_camera() {
    if windows_build() < 22000 {
        return;
    }
    match run_camera_setup() {
        Ok(()) => info!("Glide Camera pre-registered"),
        Err(e) => info!("Glide Camera pre-register skipped: {e}"),
    }
}

/// Runs `glide.exe --camera install` and waits for it in the background.
fn start_camera_setup() -> Receiver<Result<(), String>> {
    let (tx, rx) = channel();
    let _ = std::thread::Builder::new().name("camera-setup".into()).spawn(move || {
        let _ = tx.send(run_camera_setup());
    });
    rx
}

fn run_camera_setup() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(exe)
        .args(["--camera", "install"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Glide Camera setup: {e}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if started.elapsed() > Duration::from_secs(45) => {
                let _ = child.kill();
                return Err("Glide Camera setup took too long".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("Glide Camera setup: {e}")),
        }
    };
    let mut detail = String::new();
    if let Some(mut err) = child.stderr.take() {
        use std::io::Read;
        let _ = err.read_to_string(&mut detail);
    }
    match status.code() {
        Some(0) => Ok(()),
        Some(EXIT_OLD_WINDOWS) => Err("The Mac's camera needs Windows 11".into()),
        Some(EXIT_NO_DLL) => Err("This PC's processor isn't supported for the Mac's camera yet".into()),
        Some(EXIT_PRIVACY) => Err("Camera access is off in Windows Settings > Privacy & security > Camera".into()),
        _ => Err(format!("Glide Camera couldn't be set up: {}", detail.trim())),
    }
}

// ---------------------------------------------------------------- setup

const EXIT_OLD_WINDOWS: i32 = 10;
const EXIT_NO_DLL: i32 = 11;
const EXIT_PRIVACY: i32 = 12;
const EXIT_FAILED: i32 = 13;
const CAMERA_NAME: &str = "Glide Camera";

static DLL_X64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/camera-x64.dll"));
static DLL_ARM64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/camera-arm64.dll"));

fn native_arm64() -> bool {
    use windows::Win32::System::SystemInformation::*;
    let mut si = SYSTEM_INFO::default();
    unsafe {
        GetNativeSystemInfo(&mut si);
        si.Anonymous.Anonymous.wProcessorArchitecture == PROCESSOR_ARCHITECTURE_ARM64
    }
}

fn windows_build() -> u32 {
    super::engine::os_build()
}

fn clsid_string() -> String {
    format!("{{{:?}}}", GUID::from_u128(CLSID))
}

/// glide-camera's CLSID (crates/glide-camera/src/lib.rs).
const CLSID: u128 = 0xf030c876_eef8_4e5c_ae39_c7aa1d8874e8;

/// `glide.exe --camera install|remove`, run as SYSTEM by the agent or the uninstaller.
pub fn camera_main(args: &[String]) -> Result<()> {
    let code = match args.get(2).map(String::as_str) {
        Some("install") => match camera_install() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e:#}");
                e.downcast_ref::<SetupExit>().map(|s| s.0).unwrap_or(EXIT_FAILED)
            }
        },
        Some("remove") => {
            if let Err(e) = camera_remove() {
                eprintln!("{e:#}");
            }
            0
        }
        Some("check") => match camera_check() {
            Ok(info) => {
                println!("{info}");
                0
            }
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        },
        _ => 2,
    };
    std::process::exit(code)
}

#[derive(Debug)]
struct SetupExit(i32);

impl std::fmt::Display for SetupExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}", self.0)
    }
}

impl std::error::Error for SetupExit {}

fn camera_dir() -> PathBuf {
    super::install::install_dir().join("camera")
}

fn camera_install() -> Result<()> {
    if windows_build() < 22000 {
        return Err(SetupExit(EXIT_OLD_WINDOWS).into());
    }
    let dll = if native_arm64() { DLL_ARM64 } else { DLL_X64 };
    if dll.is_empty() {
        return Err(SetupExit(EXIT_NO_DLL).into());
    }
    // A new name for every build: Frame Server may still hold the old one.
    use sha2::Digest;
    let hash = sha2::Sha256::digest(dll);
    let name = format!("glide-camera-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}.dll", hash[0], hash[1], hash[2], hash[3], hash[4], hash[5]);
    let dir = camera_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(&name);
    if std::fs::read(&path).ok().as_deref() != Some(dll) {
        let tmp = dir.join(format!("{name}.tmp"));
        std::fs::write(&tmp, dll)?;
        std::fs::rename(&tmp, &path)?;
    }
    if let Ok(list) = std::fs::read_dir(&dir) {
        for e in list.flatten() {
            if e.file_name().to_string_lossy() != name {
                let _ = std::fs::remove_file(e.path()); // fails while Frame Server holds it
            }
        }
    }
    // Ensure Windows Frame Server (Local Service) and sandboxed/desktop apps
    // can always load the virtual camera DLL even under hardened Program Files ACLs.
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("icacls")
            .arg(&dir)
            .args([
                "/grant",
                "*S-1-5-19:(OI)(CI)RX",
                "/grant",
                "*S-1-15-2-1:(OI)(CI)RX",
                "/grant",
                "*S-1-5-32-545:(OI)(CI)RX",
                "/Q",
            ])
            .creation_flags(0x0800_0000)
            .status();
    }
    register_class(&path)?;
    with_virtual_camera(|cam| unsafe {
        match cam.Start(None) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == windows::Win32::Foundation::E_ACCESSDENIED => Err(SetupExit(EXIT_PRIVACY).into()),
            Err(e) => Err(anyhow::Error::from(e).context("start the camera")),
        }
    })
}

fn camera_remove() -> Result<()> {
    let r = if windows_build() >= 22000 { with_virtual_camera(|cam| unsafe { cam.Remove().context("remove the camera") }) } else { Ok(()) };
    let _ = unregister_class();
    let _ = std::fs::remove_dir_all(camera_dir());
    r
}

/// Enumerates video capture devices the way Teams and Chrome do, verifies
/// "Glide Camera" is listed, activates it through Windows Frame Server, and
/// checks its presentation descriptor.
fn camera_check() -> Result<String> {
    use windows::Win32::Media::MediaFoundation::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let res = (|| -> Result<String> {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.context("MFCreateAttributes")?;
            attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
            let mut raw_list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFEnumDeviceSources(&attrs, &mut raw_list, &mut count)?;
            let mut names = Vec::new();
            let mut matched: Option<IMFActivate> = None;
            if !raw_list.is_null() {
                let slice = std::slice::from_raw_parts(raw_list, count as usize);
                for item in slice {
                    if let Some(act) = item {
                        let mut name_ptr = windows::core::PWSTR::null();
                        let mut len = 0u32;
                        let name = if act.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut name_ptr, &mut len).is_ok() {
                            let s = name_ptr.to_string().unwrap_or_default();
                            CoTaskMemFree(Some(name_ptr.0 as *const _));
                            s
                        } else {
                            String::new()
                        };
                        if name.starts_with(CAMERA_NAME) && matched.is_none() {
                            matched = Some(act.clone());
                        }
                        names.push(name);
                    }
                }
                for i in 0..count as usize {
                    std::ptr::drop_in_place(raw_list.add(i));
                }
                CoTaskMemFree(Some(raw_list as *const _));
            }
            let Some(act) = matched else {
                bail!("Glide Camera not enumerated by Media Foundation (found: {names:?})");
            };
            let source: IMFMediaSource = act.ActivateObject().context("activate Glide Camera in Frame Server")?;
            let pd = source.CreatePresentationDescriptor().context("CreatePresentationDescriptor")?;
            let streams = pd.GetStreamDescriptorCount()?;
            let _ = source.Shutdown();
            Ok(format!("Glide Camera active in Frame Server ({streams} stream(s); all cameras: {names:?})"))
        })();
        let _ = MFShutdown();
        res
    }
}

fn class_key() -> String {
    format!("SOFTWARE\\Classes\\CLSID\\{}", clsid_string())
}

fn set_reg(path: &str, name: Option<&str>, value: &str) -> Result<()> {
    use windows::Win32::System::Registry::*;
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(path), None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None)
            .ok()?;
        let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
        let name = name.map(HSTRING::from);
        let r = RegSetValueExW(key, name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())), None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(key);
        r.ok()?;
    }
    Ok(())
}

fn register_class(dll: &std::path::Path) -> Result<()> {
    set_reg(&class_key(), None, CAMERA_NAME)?;
    let server = format!("{}\\InprocServer32", class_key());
    set_reg(&server, None, &dll.to_string_lossy())?;
    set_reg(&server, Some("ThreadingModel"), "Both")
}

fn unregister_class() -> Result<()> {
    use windows::Win32::System::Registry::*;
    unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(class_key())).ok()? };
    Ok(())
}

/// Opens Glide Camera (creating it if needed) and runs `f` on it.
fn with_virtual_camera(f: impl FnOnce(&windows::Win32::Media::MediaFoundation::IMFVirtualCamera) -> Result<()>) -> Result<()> {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    type Create = unsafe extern "system" fn(
        MFVirtualCameraType,
        MFVirtualCameraLifetime,
        MFVirtualCameraAccess,
        PCWSTR,
        PCWSTR,
        *const GUID,
        u32,
        *mut *mut c_void,
    ) -> HRESULT;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // Loaded at run time: glide.exe must start on Windows 10, which lacks it.
        let dll = LoadLibraryExW(windows::core::w!("mfsensorgroup.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|_| SetupExit(EXIT_OLD_WINDOWS))?;
        let create: Create = std::mem::transmute(
            GetProcAddress(dll, windows::core::s!("MFCreateVirtualCamera")).ok_or(SetupExit(EXIT_OLD_WINDOWS))?,
        );
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let name = HSTRING::from(CAMERA_NAME);
        let source = HSTRING::from(clsid_string());
        let mut raw = std::ptr::null_mut();
        let hr = create(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_System,
            MFVirtualCameraAccess_AllUsers,
            PCWSTR(name.as_ptr()),
            PCWSTR(source.as_ptr()),
            std::ptr::null(),
            0,
            &mut raw,
        );
        let result = if hr == windows::Win32::Foundation::E_ACCESSDENIED {
            Err(SetupExit(EXIT_PRIVACY).into())
        } else if let Err(e) = hr.ok() {
            Err(anyhow::Error::from(e).context("create the camera"))
        } else if raw.is_null() {
            Err(anyhow!("create the camera: nothing returned"))
        } else {
            let cam = IMFVirtualCamera::from_raw(raw);
            let r = f(&cam);
            let _ = cam.Shutdown();
            r
        };
        let _ = MFShutdown();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: &str, name: &str) -> (String, String) {
        (id.into(), name.into())
    }

    #[test]
    fn finds_cables_including_unitra() {
        let render = vec![
            ep("r0", "Speakers (Realtek(R) Audio)"),
            ep("r1", "Line 1 (Virtual Audio Cable)"),
            ep("r2", "Speakers (Unitra Virtual Audio Cable)"),
            ep("r3", "CABLE Input (VB-Audio Virtual Cable)"),
        ];
        let capture = vec![
            ep("c0", "Microphone Array (Realtek(R) Audio)"),
            ep("c1", "Line 1 (Virtual Audio Cable)"),
            ep("c2", "Microphone Array (Unitra Virtual Audio Cable)"),
            ep("c3", "CABLE Output (VB-Audio Virtual Cable)"),
        ];
        // VB-CABLE wins if explicitly installed.
        let c = find_cable(&render, &capture).unwrap();
        assert_eq!((c.render_id.as_str(), c.capture_id.as_str()), ("r3", "c3"));
        // Otherwise Glide's bundled Unitra cable is found even though Windows names
        // its endpoints "Speakers (Unitra Virtual Audio Cable)" and "Microphone Array (...)".
        let c = find_cable(&render[..3], &capture[..3]).unwrap();
        assert_eq!((c.render_id.as_str(), c.capture_id.as_str()), ("r2", "c2"));
        // Also matches legacy Unitra Speaker / Unitra Microphone names.
        let c = find_cable(&[ep("ru", "Unitra Speaker")], &[ep("cu", "Unitra Microphone")]).unwrap();
        assert_eq!((c.render_id.as_str(), c.capture_id.as_str()), ("ru", "cu"));
        // Falls back to Virtual Audio Cable.
        let c = find_cable(&render[..2], &capture[..2]).unwrap();
        assert_eq!(c.capture_id, "c1");
        assert!(find_cable(&render[..1], &capture[..1]).is_none());
        // Cable render endpoints are recognised for loopback/default-speaker protection.
        assert!(!is_cable_render("Speakers (Realtek(R) Audio)"));
        assert!(is_cable_render("Speakers (Unitra Virtual Audio Cable)"));
        assert!(is_cable_render("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_cable_render("Line 1 (Virtual Audio Cable)"));
    }
}
