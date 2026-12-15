//! The Mac's microphone and camera on Windows (1.3.0). Runs in the agent.
//!
//! Microphone: Windows has no signed driver Glide could ship to add a
//! microphone, so the Mac's microphone is played into a virtual audio cable
//! installed on the PC (VB-CABLE, or Virtual Audio Cable). Apps record from
//! the cable's other end, which Glide makes the default microphone while the
//! Mac is connected, and gives back afterwards.
//!
//! Camera: a Windows 11 virtual camera, "Glide Camera", whose media source
//! (crates/glide-camera) runs in Frame Server. glide.exe carries that DLL and
//! registers it (`glide.exe --camera install`, a separate process so a
//! failure there can't take the agent down). The agent decodes the Mac's
//! camera and leaves the pictures in shared memory for it.
//!
//! The Mac only switches its microphone and camera on while an app on the
//! PC uses them, so its privacy lights mean what they say, and AirPods keep
//! their better sound until a call starts.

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
    let mut camera: Option<CameraOut> = None;
    let mut camera_state = not_offered();
    let mut setup: Option<Receiver<Result<(), String>>> = None;
    let mut reported: Option<Report> = None;
    let mut tick = Instant::now() - Duration::from_secs(1);
    let mut camera_was_used = false;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(DevCmd::Offer { mic: m, camera: c }) => {
                if m && !offered.0 {
                    mic_retry_at = Some(Instant::now());
                } else if !m && offered.0 {
                    mic = None;
                    restore_defaults();
                    mic_state = not_offered();
                    mic_retry_at = None;
                }
                if c && !offered.1 {
                    camera_state = DeviceState::Unavailable("Setting up Glide Camera…".into());
                    setup = Some(start_camera_setup());
                } else if !c && offered.1 {
                    camera = None;
                    setup = None;
                    camera_state = not_offered();
                }
                offered = (m, c);
                tick = Instant::now() - Duration::from_secs(1);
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
        }
        if tick.elapsed() < Duration::from_millis(400) {
            continue;
        }
        tick = Instant::now();
        // Microphone: (re)start while offered; report whether an app records.
        if offered.0 {
            if mic.as_ref().is_some_and(|m| m.ended.load(Ordering::Relaxed)) {
                mic = None;
                mic_retry_at = Some(Instant::now() + Duration::from_secs(3));
            }
            if mic.is_none() && mic_retry_at.is_some_and(|t| Instant::now() >= t) {
                mic_retry_at = Some(Instant::now() + Duration::from_secs(5));
                match MicOut::start() {
                    Ok(m) => {
                        mic = Some(m);
                        mic_retry_at = None;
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
                mic_state = if capture_in_use(&m.cable.capture_id) { DeviceState::InUse } else { DeviceState::Ready };
            }
        }
        // Camera: report whether an app takes pictures, and at what size.
        let mut camera_format = None;
        if let Some(c) = &camera {
            match c.ring.ring.demand(unsafe { GetTickCount64() }) {
                Some((w, h, fps)) => {
                    camera_state = DeviceState::InUse;
                    camera_format = Some(CameraFormat {
                        width: w.min(u16::MAX as u32) as u16,
                        height: h.min(u16::MAX as u32) as u16,
                        fps: fps.clamp(1, 60) as u8,
                    });
                    if !camera_was_used {
                        emit(AgentEvent::CameraKeyframe);
                    }
                    camera_was_used = true;
                }
                None => {
                    camera_state = DeviceState::Ready;
                    camera_was_used = false;
                }
            }
        }
        let report = Report { mic: mic_state.clone(), camera: camera_state.clone(), camera_format };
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

unsafe fn name_of(device: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(value) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        value.to_string()
    }
}

/// Active endpoints of one direction: (id, name).
unsafe fn endpoints(devices: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<(String, String)> {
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

/// The installed cable, VB-CABLE first.
fn find_cable(render: &[(String, String)], capture: &[(String, String)]) -> Option<Cable> {
    let find = |name: &str| capture.iter().find(|(_, n)| n.eq_ignore_ascii_case(name));
    let mut found: Vec<(u8, Cable)> = Vec::new();
    for (rid, rname) in render {
        let pair = if rname.contains("CABLE") && rname.contains("Input") {
            find(&rname.replacen("Input", "Output", 1)).map(|c| (0, c))
        } else if rname.contains("Virtual Audio Cable") {
            find(rname).map(|c| (1, c))
        } else if rname.contains("Unitra Speaker") {
            capture.iter().find(|(_, n)| n.contains("Unitra Microphone")).map(|c| (2, c))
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

const NO_CABLE: &str = "To use the Mac's microphone, install VB-CABLE (vb-audio.com/Cable) on this PC";

struct MicOut {
    tx: SyncSender<(u32, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    cable: Cable,
}

impl MicOut {
    fn start() -> Result<MicOut> {
        let devices: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let (render, capture) = unsafe { (endpoints(&devices, eRender), endpoints(&devices, eCapture)) };
        let cable = find_cable(&render, &capture).ok_or_else(|| anyhow!(NO_CABLE))?;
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
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                400_000, // 40 ms
                0,
                &format,
                None,
            )
            .context("open the cable")?;
        let event = CreateEventW(None, false, false, PCWSTR::null())?;
        let _event = Handle(event);
        client.SetEventHandle(event)?;
        let render: IAudioRenderClient = client.GetService()?;
        let frames = client.GetBufferSize()? as usize;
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
            let _ = WaitForSingleObject(event, 50);
            while let Ok((seq, data)) = rx.try_recv() {
                pcm.clear();
                if dec.decode(seq, &data, &mut pcm) {
                    jitter.push(&pcm);
                    packets += 1;
                }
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
                info!("microphone: {packets} packets, {} underruns, {:.0} ms buffered", jitter.underruns, jitter.buffered_ms());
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

fn set_default(id: &str, roles: &[ERole]) -> Result<()> {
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

fn default_id(devices: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) -> Option<String> {
    unsafe { devices.GetDefaultAudioEndpoint(flow, role).ok().map(|d| id_of(&d)) }
}

/// Makes the cable the default microphone, remembering the PC's own, and
/// keeps the cable from being the default speaker (its sound would go into
/// the call instead of to the Mac).
fn make_default_microphone(devices: &IMMDeviceEnumerator, cable: &Cable, render: &[(String, String)]) {
    if default_id(devices, eRender, eConsole).as_deref() == Some(&cable.render_id) {
        if let Some((id, name)) = render.iter().find(|(id, _)| *id != cable.render_id) {
            info!("microphone: {name} is the default speaker again, not the cable");
            let _ = set_default(id, &[eConsole, eMultimedia, eCommunications]);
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
    register_class(&path)?;
    with_virtual_camera(|cam| unsafe { cam.Start(None).context("start the camera") })
}

fn camera_remove() -> Result<()> {
    let r = if windows_build() >= 22000 { with_virtual_camera(|cam| unsafe { cam.Remove().context("remove the camera") }) } else { Ok(()) };
    let _ = unregister_class();
    let _ = std::fs::remove_dir_all(camera_dir());
    r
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
    fn finds_vb_cable_first() {
        let render = vec![
            ep("r0", "Speakers (Realtek(R) Audio)"),
            ep("r1", "Line 1 (Virtual Audio Cable)"),
            ep("r2", "CABLE Input (VB-Audio Virtual Cable)"),
        ];
        let capture = vec![
            ep("c0", "Microphone Array (Realtek(R) Audio)"),
            ep("c1", "Line 1 (Virtual Audio Cable)"),
            ep("c2", "CABLE Output (VB-Audio Virtual Cable)"),
        ];
        let c = find_cable(&render, &capture).unwrap();
        assert_eq!((c.render_id.as_str(), c.capture_id.as_str()), ("r2", "c2"));
        let c = find_cable(&render[..2], &capture).unwrap();
        assert_eq!(c.capture_id, "c1");
        assert!(find_cable(&render[..1], &capture).is_none());
    }
}
