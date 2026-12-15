//! Virtual audio cable: lets apps on the PC (like Teams or Zoom) record
//! from the Mac's microphone without installing a separate third-party cable.
//!
//! Uses UnitraMic (github.com/unitra-ai/Unitra.Mic.Driver, MIT licence,
//! Microsoft-attestation-signed for Windows 10 2004+ and Windows 11 x64; see
//! driver/audio/LICENSE-UnitraMic.txt and THIRD_PARTY_NOTICES-UnitraMic.md).
//! Whatever Glide plays into its speaker end appears bit-exact at 48 kHz
//! stereo on its microphone end.

use super::devices::{default_id, endpoints, is_cable_render, set_default};
use super::install::install_dir;
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::info;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Registry::*;
use windows::core::{GUID, HSTRING, PCWSTR, w};

const HARDWARE_ID: &str = r"ROOT\VirtualAudioDriver";
/// DriverVer of the bundled Microsoft-attestation-signed package.
const DRIVER_VERSION: &str = "13.22.34.250";
const STATE_KEY: &str = r"SOFTWARE\Glide";
const REG_VALUE: &str = "AudioDriver";

/// Class GUID for MEDIA ({4d36e96c-e325-11ce-bfc1-08002be10318}).
const DEVCLASS_MEDIA: GUID = GUID::from_u128(0x4d36e96c_e325_11ce_bfc1_08002be10318);

static INF_X64: &[u8] = include_bytes!("../../driver/audio/x64/VirtualAudioDriver.inf");
static SYS_X64: &[u8] = include_bytes!("../../driver/audio/x64/VirtualAudioDriver.sys");
static CAT_X64: &[u8] = include_bytes!("../../driver/audio/x64/virtualaudiodriver.cat");

static INSTALL_LOCK: Mutex<()> = Mutex::new(());

fn dir() -> PathBuf {
    install_dir().join("audio")
}

fn native_arm64() -> bool {
    use windows::Win32::System::SystemInformation::*;
    let mut si = SYSTEM_INFO::default();
    unsafe {
        GetNativeSystemInfo(&mut si);
        si.Anonymous.Anonymous.wProcessorArchitecture == PROCESSOR_ARCHITECTURE_ARM64
    }
}

fn write_if_changed(path: &std::path::Path, bytes: &[u8]) -> Result<bool> {
    if std::fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(false);
    }
    std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(true)
}

fn reg_get(key: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 260];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    let n = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buf[..n.min(buf.len())]))
}

fn reg_set(key: &str, name: &str, value: &str) -> Result<()> {
    unsafe {
        let mut h = HKEY::default();
        RegCreateKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut h, None)
            .ok()?;
        let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
        let r = RegSetValueExW(h, &HSTRING::from(name), None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(h);
        r.ok()?;
    }
    Ok(())
}

/// Snapshot of real (non-cable) default endpoints before installing the driver,
/// so Windows auto-selecting the new virtual speaker/mic never steals them.
struct SavedDefaults {
    render_console: Option<String>,
    render_comms: Option<String>,
    capture_console: Option<String>,
    capture_comms: Option<String>,
}

fn snapshot_real_defaults() -> SavedDefaults {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(devices) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return SavedDefaults { render_console: None, render_comms: None, capture_console: None, capture_comms: None };
        };
        let render = endpoints(&devices, eRender);
        let capture = endpoints(&devices, eCapture);
        let real_render = |id: Option<String>| -> Option<String> {
            let id = id?;
            render.iter().find(|(i, n)| i == &id && !is_cable_render(n)).map(|(i, _)| i.clone())
        };
        let real_capture = |id: Option<String>| -> Option<String> {
            let id = id?;
            capture.iter().find(|(i, n)| i == &id && !is_unitra_name(n)).map(|(i, _)| i.clone())
        };
        SavedDefaults {
            render_console: real_render(default_id(&devices, eRender, eConsole)),
            render_comms: real_render(default_id(&devices, eRender, eCommunications)),
            capture_console: real_capture(default_id(&devices, eCapture, eConsole)),
            capture_comms: real_capture(default_id(&devices, eCapture, eCommunications)),
        }
    }
}

fn is_unitra_name(name: &str) -> bool {
    name.to_ascii_lowercase().contains("unitra")
}

/// Waits briefly for the newly installed Unitra endpoints to settle, then
/// puts back any real speaker or microphone Windows switched away from.
fn protect_defaults_after_install(saved: &SavedDefaults) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(devices) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return };
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_endpoints = false;
        while Instant::now() < deadline {
            let render = endpoints(&devices, eRender);
            let capture = endpoints(&devices, eCapture);
            let has_r = render.iter().any(|(_, n)| is_unitra_name(n));
            let has_c = capture.iter().any(|(_, n)| is_unitra_name(n));
            if has_r && has_c {
                saw_endpoints = true;
                // Give Windows' AudioEndpointBuilder a moment to finish any default switch.
                std::thread::sleep(Duration::from_millis(250));
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        let render = endpoints(&devices, eRender);
        let capture = endpoints(&devices, eCapture);
        fn name_of_id<'a>(list: &'a [(String, String)], id: Option<&str>) -> Option<&'a str> {
            let id = id?;
            list.iter().find(|(i, _)| i == id).map(|(_, n)| n.as_str())
        }
        // Never leave the virtual cable as the PC's default playback device.
        let cur_rc = default_id(&devices, eRender, eConsole);
        if name_of_id(&render, cur_rc.as_deref()).is_some_and(is_cable_render) {
            let target = saved
                .render_console
                .as_deref()
                .or_else(|| render.iter().find(|(_, n)| !is_cable_render(n)).map(|(i, _)| i.as_str()));
            if let Some(id) = target {
                let _ = set_default(id, &[eConsole, eMultimedia]);
                info!("virtual audio: restored default speaker");
            }
        }
        let cur_rcomm = default_id(&devices, eRender, eCommunications);
        if name_of_id(&render, cur_rcomm.as_deref()).is_some_and(is_cable_render) {
            let target = saved
                .render_comms
                .as_deref()
                .or(saved.render_console.as_deref())
                .or_else(|| render.iter().find(|(_, n)| !is_cable_render(n)).map(|(i, _)| i.as_str()));
            if let Some(id) = target {
                let _ = set_default(id, &[eCommunications]);
                info!("virtual audio: restored default communications speaker");
            }
        }
        // Keep the PC's real microphone as default until a Mac session starts.
        let cur_cc = default_id(&devices, eCapture, eConsole);
        if name_of_id(&capture, cur_cc.as_deref()).is_some_and(is_unitra_name) {
            if let Some(id) = saved.capture_console.as_deref() {
                let _ = set_default(id, &[eConsole, eMultimedia]);
            }
        }
        let cur_ccomm = default_id(&devices, eCapture, eCommunications);
        if name_of_id(&capture, cur_ccomm.as_deref()).is_some_and(is_unitra_name) {
            if let Some(id) = saved.capture_comms.as_deref().or(saved.capture_console.as_deref()) {
                let _ = set_default(id, &[eCommunications]);
            }
        }
        if saw_endpoints {
            info!("virtual audio: endpoints active");
        }
    }
}

/// Installs (or updates) the Microsoft-signed virtual audio cable on x64
/// Windows 10 2004+ / Windows 11. Safe to call at every service start and on
/// demand. Returns Ok(true) if the bundled driver is installed and enabled.
pub fn install() -> Result<bool> {
    if native_arm64() || super::engine::os_build() < 19041 {
        return Ok(false);
    }
    let _guard = INSTALL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let d = dir();
    std::fs::create_dir_all(&d)?;
    let mut changed = write_if_changed(&d.join("VirtualAudioDriver.inf"), INF_X64)?;
    changed |= write_if_changed(&d.join("VirtualAudioDriver.sys"), SYS_X64)?;
    changed |= write_if_changed(&d.join("virtualaudiodriver.cat"), CAT_X64)?;

    let existing = Device::find();
    let up_to_date = existing.is_some()
        && !changed
        && reg_get(STATE_KEY, REG_VALUE).as_deref() == Some(DRIVER_VERSION);
    if up_to_date {
        if let Some(dev) = existing {
            if !dev.enabled() {
                let saved = snapshot_real_defaults();
                let _ = dev.set_enabled(true);
                protect_defaults_after_install(&saved);
            }
        }
        return Ok(true);
    }

    let saved = snapshot_real_defaults();
    let created = if existing.is_none() {
        create_device()?;
        true
    } else {
        false
    };
    let inf = HSTRING::from(d.join("VirtualAudioDriver.inf").as_os_str());
    let mut reboot = windows::core::BOOL(0);
    let r = unsafe { UpdateDriverForPlugAndPlayDevicesW(None, &HSTRING::from(HARDWARE_ID), &inf, INSTALLFLAG_FORCE, Some(&mut reboot)) };
    if let Err(e) = r {
        if created {
            if let Some(dev) = Device::find() {
                unsafe {
                    let _ = SetupDiCallClassInstaller(DIF_REMOVE, dev.set, Some(&dev.data));
                }
            }
        }
        return Err(e).context("install the virtual audio driver");
    }
    if !reboot.as_bool() {
        // Give PnP a moment to finish starting the newly installed audio device.
        let mut problem = false;
        let mut st = String::new();
        for _ in 0..10 {
            if let Some(dev) = Device::find() {
                problem = dev.has_problem();
                st = dev.status();
                if !problem {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if problem {
            if created {
                if let Some(dev) = Device::find() {
                    unsafe {
                        let _ = SetupDiCallClassInstaller(DIF_REMOVE, dev.set, Some(&dev.data));
                    }
                }
            }
            bail!("virtual audio driver failed to start ({st})");
        }
    }
    reg_set(STATE_KEY, REG_VALUE, DRIVER_VERSION)?;
    info!("virtual audio driver {DRIVER_VERSION} installed{}", if reboot.as_bool() { " (restart pending)" } else { "" });
    protect_defaults_after_install(&saved);
    Ok(true)
}

pub fn uninstall() {
    while let Some(dev) = Device::find() {
        unsafe {
            if SetupDiCallClassInstaller(DIF_REMOVE, dev.set, Some(&dev.data)).is_err() {
                break;
            }
        }
    }
    let inf = HSTRING::from(dir().join("VirtualAudioDriver.inf").as_os_str());
    unsafe {
        let _ = DiUninstallDriverW(None, &inf, DIUNINSTALLDRIVER_FLAGS(0), None);
        let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(STATE_KEY), &HSTRING::from(REG_VALUE));
    }
    let _ = std::fs::remove_dir_all(dir());
}

pub fn health() -> serde_json::Value {
    let dev = Device::find();
    serde_json::json!({
        "bundled": DRIVER_VERSION,
        "installed": reg_get(STATE_KEY, REG_VALUE),
        "device": dev.as_ref().map(|d| d.status()),
        "enabled": dev.as_ref().is_some_and(|d| d.enabled()),
        "files": dir().join("VirtualAudioDriver.sys").exists(),
    })
}

fn create_device() -> Result<()> {
    unsafe {
        let set = SetupDiCreateDeviceInfoList(Some(&DEVCLASS_MEDIA), None)?;
        let list = DevList(set);
        let mut data = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        SetupDiCreateDeviceInfoW(list.0, w!("MEDIA"), &DEVCLASS_MEDIA, PCWSTR::null(), None, DICD_GENERATE_ID, Some(&mut data))?;
        let ids: Vec<u16> = HARDWARE_ID.encode_utf16().chain([0, 0]).collect();
        let bytes = std::slice::from_raw_parts(ids.as_ptr() as *const u8, ids.len() * 2);
        SetupDiSetDeviceRegistryPropertyW(list.0, &mut data, SPDRP_HARDWAREID, Some(bytes))?;
        SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list.0, Some(&data)).context("register the virtual audio device")?;
    }
    Ok(())
}

struct DevList(HDEVINFO);

impl Drop for DevList {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

struct Device {
    set: HDEVINFO,
    data: SP_DEVINFO_DATA,
    _list: DevList,
}

impl Device {
    fn find() -> Option<Device> {
        unsafe {
            let set = SetupDiGetClassDevsW(Some(&DEVCLASS_MEDIA), PCWSTR::null(), None, SETUP_DI_GET_CLASS_DEVS_FLAGS(0)).ok()?;
            let list = DevList(set);
            for i in 0..256 {
                let mut data = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
                if SetupDiEnumDeviceInfo(set, i, &mut data).is_err() {
                    break;
                }
                let mut buf = [0u8; 1024];
                let mut size = 0u32;
                if SetupDiGetDeviceRegistryPropertyW(set, &data, SPDRP_HARDWAREID, None, Some(&mut buf), Some(&mut size)).is_err() {
                    continue;
                }
                let words: Vec<u16> = buf[..(size as usize).min(buf.len())].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let ids = String::from_utf16_lossy(&words);
                if ids.split('\0').any(|s| s.eq_ignore_ascii_case(HARDWARE_ID)) {
                    return Some(Device { set, data, _list: list });
                }
            }
            None
        }
    }

    fn enabled(&self) -> bool {
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        let r = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, self.data.DevInst, 0) };
        r == CR_SUCCESS && problem == CM_PROB(0)
    }

    fn has_problem(&self) -> bool {
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        let r = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, self.data.DevInst, 0) };
        r == CR_SUCCESS && problem != CM_PROB(0)
    }

    fn status(&self) -> String {
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        let r = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, self.data.DevInst, 0) };
        format!("status {:#x}, problem {}, cr {}", status.0, problem.0, r.0)
    }

    fn set_enabled(&self, on: bool) -> Result<()> {
        let params = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: if on { DICS_ENABLE } else { DICS_DISABLE },
            Scope: DICS_FLAG_GLOBAL,
            HwProfile: 0,
        };
        unsafe {
            SetupDiSetClassInstallParamsW(
                self.set,
                Some(&self.data),
                Some(&params.ClassInstallHeader),
                std::mem::size_of::<SP_PROPCHANGE_PARAMS>() as u32,
            )?;
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, self.set, Some(&self.data))
                .with_context(|| format!("switch the virtual audio device {}", if on { "on" } else { "off" }))?;
        }
        Ok(())
    }
}
