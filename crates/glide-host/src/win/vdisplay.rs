//! Virtual display. While a Mac is connected, the PC draws its desktop on a
//! virtual monitor with the exact shape and size of the Mac's screen, and the
//! PC's own screens go dark, as with Windows App. With the lid closed it is the
//! only picture there is to stream.
//!
//! The monitor comes from the Virtual Display Driver
//! (github.com/VirtualDrivers/Virtual-Display-Driver, MIT licence, signed by
//! SignPath Foundation; see driver/LICENSE-MttVDD.txt). Glide installs it
//! switched off and only switches it on during a session.

use super::install::install_dir;
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID};
use windows::Win32::Security::Cryptography::*;
use windows::Win32::System::Registry::*;
use windows::core::{HSTRING, PCWSTR, w};

const HARDWARE_ID: &str = r"Root\MttVDD";
/// DriverVer of the bundled package; a different value reinstalls it.
const DRIVER_VERSION: &str = "26.12.3.103";
const DRIVER_KEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
const STATE_KEY: &str = r"SOFTWARE\Glide";

struct Package {
    inf: &'static [u8],
    dll: &'static [u8],
    cat: &'static [u8],
}

static X64: Package = Package {
    inf: include_bytes!("../../driver/x64/MttVDD.inf"),
    dll: include_bytes!("../../driver/x64/MttVDD.dll"),
    cat: include_bytes!("../../driver/x64/MttVDD.cat"),
};
static ARM64: Package = Package {
    inf: include_bytes!("../../driver/arm64/MttVDD.inf"),
    dll: include_bytes!("../../driver/arm64/MttVDD.dll"),
    cat: include_bytes!("../../driver/arm64/MttVDD.cat"),
};
/// The catalog's signer, trusted so the driver installs without a prompt.
static SIGNER: &[u8] = include_bytes!("../../driver/signpath.cer");
static SETTINGS: &str = include_str!("../../driver/vdd_settings.xml");
/// In the settings since the virtual monitor also runs at 120 Hz.
const RATES: &str = "<g_refresh_rate>120</g_refresh_rate>";

/// Common sizes always offered besides the ones Macs asked for.
const STANDARD: [(u32, u32); 11] = [
    (1920, 1080),
    (1920, 1200),
    (2560, 1440),
    (2560, 1600),
    (3840, 2160),
    (1680, 1050),
    (1600, 900),
    (1440, 900),
    (1366, 768),
    (1280, 800),
    (1280, 720),
];

/// Driver files and its settings live together; Program Files is readable by
/// the driver's host process and writable only by administrators.
fn dir() -> PathBuf {
    install_dir().join("display")
}

fn settings_path() -> PathBuf {
    dir().join("vdd_settings.xml")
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

// ---------------------------------------------------------------- install

/// Installs (or updates) the driver, switched off. Safe to call at every start.
pub fn install() -> Result<()> {
    let pkg = if native_arm64() { &ARM64 } else { &X64 };
    let d = dir();
    std::fs::create_dir_all(&d)?;
    let mut changed = write_if_changed(&d.join("MttVDD.inf"), pkg.inf)?;
    changed |= write_if_changed(&d.join("MttVDD.dll"), pkg.dll)?;
    changed |= write_if_changed(&d.join("MttVDD.cat"), pkg.cat)?;
    // Settings from an older Glide lack the 120 Hz modes: rewrite them,
    // keeping the sizes Macs asked for.
    match std::fs::read_to_string(settings_path()) {
        Ok(xml) if xml.contains(RATES) => {}
        Ok(xml) => {
            let kept: Vec<(u32, u32)> = sizes_in(&xml).into_iter().filter(|s| !STANDARD.contains(s)).collect();
            write_settings(&kept, 1)?;
        }
        Err(_) => {
            write_settings(&[], 1)?;
        }
    }
    reg_set(DRIVER_KEY, "VDDPATH", &d.display().to_string())?;
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(STATE_KEY), w!("DisplayFailed"));
    }
    trust_signer()?;

    let created = if Device::find().is_none() {
        create_device()?;
        true
    } else {
        false
    };
    if created || changed || reg_get(STATE_KEY, "DisplayDriver").as_deref() != Some(DRIVER_VERSION) {
        let inf = HSTRING::from(d.join("MttVDD.inf").as_os_str());
        let mut reboot = windows::core::BOOL(0);
        let r = unsafe { UpdateDriverForPlugAndPlayDevicesW(None, &HSTRING::from(HARDWARE_ID), &inf, INSTALLFLAG_FORCE, Some(&mut reboot)) };
        if let Err(e) = r {
            // Blocked (IT policy, antivirus): leave no driverless device behind.
            if created {
                if let Some(dev) = Device::find() {
                    unsafe {
                        let _ = SetupDiCallClassInstaller(DIF_REMOVE, dev.set, Some(&dev.data));
                    }
                }
            }
            return Err(e).context("install the virtual display driver");
        }
        reg_set(STATE_KEY, "DisplayDriver", DRIVER_VERSION)?;
        info!("virtual display driver {DRIVER_VERSION} installed{}", if reboot.as_bool() { " (restart pending)" } else { "" });
    }
    // Off until a Mac connects. Right after installing, the device may still
    // be starting and refuse; try again for a while.
    let mut last = None;
    for _ in 0..20 {
        match Device::find() {
            Some(dev) if dev.enabled() => match dev.set_enabled(false) {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            },
            _ => return Ok(()),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("the virtual display stays on")))
}

pub fn uninstall() {
    if let Some(dev) = Device::find() {
        unsafe {
            let _ = SetupDiCallClassInstaller(DIF_REMOVE, dev.set, Some(&dev.data));
        }
    }
    let inf = HSTRING::from(dir().join("MttVDD.inf").as_os_str());
    unsafe {
        let _ = DiUninstallDriverW(None, &inf, DIUNINSTALLDRIVER_FLAGS(0), None);
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(DRIVER_KEY));
    }
}

fn trust_signer() -> Result<()> {
    unsafe {
        let store = CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE(0),
            None,
            CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE),
            Some(w!("TrustedPublisher").as_ptr() as _),
        )
        .context("open the trusted publishers store")?;
        let r = CertAddEncodedCertificateToStore(Some(store), X509_ASN_ENCODING, SIGNER, CERT_STORE_ADD_USE_EXISTING, None);
        let _ = CertCloseStore(Some(store), 0);
        r.context("trust the driver's publisher")?;
    }
    Ok(())
}

fn create_device() -> Result<()> {
    unsafe {
        let set = SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_DISPLAY), None)?;
        let list = DevList(set);
        let mut data = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        SetupDiCreateDeviceInfoW(list.0, w!("Display"), &GUID_DEVCLASS_DISPLAY, PCWSTR::null(), None, DICD_GENERATE_ID, Some(&mut data))?;
        let ids: Vec<u16> = HARDWARE_ID.encode_utf16().chain([0, 0]).collect();
        let bytes = std::slice::from_raw_parts(ids.as_ptr() as *const u8, ids.len() * 2);
        SetupDiSetDeviceRegistryPropertyW(list.0, &mut data, SPDRP_HARDWAREID, Some(bytes))?;
        SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list.0, Some(&data)).context("register the virtual display")?;
    }
    Ok(())
}

// ---------------------------------------------------------------- device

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
            let set = SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_DISPLAY), PCWSTR::null(), None, SETUP_DI_GET_CLASS_DEVS_FLAGS(0)).ok()?;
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
        r == CR_SUCCESS && problem != CM_PROB_DISABLED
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
                .with_context(|| format!("switch the virtual display {}", if on { "on" } else { "off" }))?;
        }
        Ok(())
    }
}

/// Whether the driver is installed and usable: installed by this version of
/// the setup, and it hasn't failed to come up since the service started
/// (then sessions use the PC's own screen without waiting for it).
pub fn installed() -> bool {
    reg_get(STATE_KEY, "DisplayDriver").as_deref() == Some(DRIVER_VERSION)
        && reg_get(STATE_KEY, "DisplayFailed").is_none()
        && Device::find().is_some()
}

// ---------------------------------------------------------------- settings

fn sizes_in(xml: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<width>") {
        rest = &rest[i + 7..];
        let w = rest.split('<').next().and_then(|s| s.trim().parse().ok());
        let Some(j) = rest.find("<height>") else { break };
        let h = rest[j + 8..].split('<').next().and_then(|s| s.trim().parse().ok());
        if let (Some(w), Some(h)) = (w, h) {
            out.push((w, h));
        }
    }
    out
}

/// How many virtual monitors the settings ask for.
fn count_in(xml: &str) -> usize {
    xml.split("<count>").nth(1).and_then(|r| r.split('<').next()).and_then(|v| v.trim().parse().ok()).unwrap_or(1)
}

/// Writes the settings with `wanted` first (the size Windows picks on its own)
/// and `count` monitors. Returns whether the file changed.
fn write_settings(wanted: &[(u32, u32)], count: usize) -> Result<bool> {
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    for &s in wanted.iter().chain(STANDARD.iter()) {
        if !sizes.contains(&s) {
            sizes.push(s);
        }
    }
    sizes.truncate(48);
    let list: String = sizes
        .iter()
        .map(|(w, h)| format!("        <resolution><width>{w}</width><height>{h}</height><refresh_rate>60</refresh_rate></resolution>\r\n"))
        .collect();
    let xml = SETTINGS.replace("        <!--RESOLUTIONS-->\r\n", &list).replace("        <!--RESOLUTIONS-->\n", &list);
    let xml = xml.replace("<count>1</count>", &format!("<count>{}</count>", count.clamp(1, 4)));
    write_if_changed(&settings_path(), xml.as_bytes())
}

// ---------------------------------------------------------------- topology

fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Vec<DISPLAYCONFIG_PATH_INFO>> {
    for _ in 0..4 {
        let (mut np, mut nm) = (0u32, 0u32);
        unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) }.ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let r = unsafe { QueryDisplayConfig(flags, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) };
        if r == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        r.ok()?;
        paths.truncate(np as usize);
        return Ok(paths);
    }
    bail!("the display layout keeps changing")
}

fn header<T>(kind: i32, adapter: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(kind),
        size: std::mem::size_of::<T>() as u32,
        adapterId: adapter,
        id,
    }
}

fn is_virtual(p: &DISPLAYCONFIG_PATH_INFO) -> bool {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: header::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME.0, p.targetInfo.adapterId, p.targetInfo.id),
        ..Default::default()
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return false;
    }
    let path = String::from_utf16_lossy(&name.monitorDevicePath).to_ascii_uppercase();
    let friendly = String::from_utf16_lossy(&name.monitorFriendlyDeviceName);
    path.contains("MTT1337") || friendly.contains("VDD by MTT")
}

fn gdi_name(p: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME.0, p.sourceInfo.adapterId, p.sourceInfo.id),
        ..Default::default()
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&name.viewGdiDeviceName).trim_end_matches('\0').to_string())
}

/// The virtual monitors' paths, one per monitor, in a fixed order: the
/// first is the main one, any others are extra Mac screens.
fn virtual_paths(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Vec<DISPLAYCONFIG_PATH_INFO> {
    let mut out: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    for p in query(flags).unwrap_or_default() {
        if p.targetInfo.targetAvailable.as_bool() && is_virtual(&p) && !out.iter().any(|q| q.targetInfo.id == p.targetInfo.id) {
            out.push(p);
        }
    }
    out.sort_by_key(|p| p.targetInfo.id);
    out
}

fn virtual_path(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Option<DISPLAYCONFIG_PATH_INFO> {
    virtual_paths(flags).into_iter().next()
}

/// For the log when the virtual monitor doesn't show up.
fn describe_targets() -> String {
    let Ok(paths) = query(QDC_ALL_PATHS) else { return "unknown".into() };
    let mut seen = Vec::new();
    for p in &paths {
        let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: header::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME.0, p.targetInfo.adapterId, p.targetInfo.id),
            ..Default::default()
        };
        let r = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
        let s = format!(
            "{} [{}] available={} active={} r={r}",
            String::from_utf16_lossy(&name.monitorFriendlyDeviceName).trim_end_matches('\0'),
            String::from_utf16_lossy(&name.monitorDevicePath).trim_end_matches('\0'),
            p.targetInfo.targetAvailable.as_bool(),
            p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0
        );
        if !seen.contains(&s) {
            seen.push(s);
        }
    }
    seen.join("; ")
}

fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if f() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Makes the virtual monitors the only active displays.
fn activate_only(ps: &[DISPLAYCONFIG_PATH_INFO]) -> Result<()> {
    let paths: Vec<DISPLAYCONFIG_PATH_INFO> = ps
        .iter()
        .map(|p| {
            let mut path = *p;
            path.flags = DISPLAYCONFIG_PATH_ACTIVE;
            path.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            path
        })
        .collect();
    let base = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
    let mut r = unsafe { SetDisplayConfig(Some(&paths), None, base | SDC_SAVE_TO_DATABASE) };
    if r != 0 {
        r = unsafe { SetDisplayConfig(Some(&paths), None, base) };
    }
    if r != 0 {
        bail!("SetDisplayConfig failed ({r})");
    }
    Ok(())
}

#[repr(C)]
struct DpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_rel: i32,
    cur_rel: i32,
    max_rel: i32,
}

#[repr(C)]
struct DpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    rel: i32,
}

/// Windows DPI scale ladder; index 0 (100 %) sits at `min_rel` relative to
/// Windows' recommended scale for the display.
const DPI_STEPS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

fn dpi_step_index(target_percent: u32) -> i32 {
    let target = if target_percent < 100 { 100 } else { target_percent };
    DPI_STEPS
        .iter()
        .enumerate()
        .min_by_key(|(_, v)| v.abs_diff(target))
        .map(|(i, _)| i as i32)
        .unwrap_or(0)
}

/// Sets the virtual display's Windows DPI scale (e.g. 100 % for 1× screens,
/// 200 % for Retina Macs so text renders natively at 1:1 physical pixels).
fn set_scale(p: &DISPLAYCONFIG_PATH_INFO, target_percent: u32) {
    let (adapter, id) = (p.sourceInfo.adapterId, p.sourceInfo.id);
    let mut get = DpiScaleGet { header: header::<DpiScaleGet>(-3, adapter, id), min_rel: 0, cur_rel: 0, max_rel: 0 };
    if unsafe { DisplayConfigGetDeviceInfo(&mut get.header) } != 0 {
        return;
    }
    let idx = dpi_step_index(target_percent);
    let desired = (get.min_rel + idx).clamp(get.min_rel, get.max_rel);
    if get.cur_rel != desired {
        let set = DpiScaleSet { header: header::<DpiScaleSet>(-4, adapter, id), rel: desired };
        let r = unsafe { DisplayConfigSetDeviceInfo(&set.header) };
        let actual_idx = (desired - get.min_rel).clamp(0, (DPI_STEPS.len() - 1) as i32) as usize;
        info!(
            "virtual display scale set to {}% (requested {}%): {}",
            DPI_STEPS[actual_idx],
            target_percent.max(100),
            if r == 0 { "ok" } else { "refused" }
        );
    }
}

/// Updates DPI scale on the already-active virtual display without changing mode.
pub fn set_active_scale(target_percent: u32) -> bool {
    let Some(active) = virtual_path(QDC_ONLY_ACTIVE_PATHS) else { return false };
    set_scale(&active, target_percent);
    true
}

/// An extra virtual monitor for another Mac screen ("Use all monitors").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extra {
    pub w: u32,
    pub h: u32,
    pub hz: u32,
    pub scale_percent: u32,
    /// Top-left corner on the PC's desktop; the main monitor is at 0, 0.
    pub x: i32,
    pub y: i32,
}

/// Shows the PC's desktop on a virtual monitor of exactly `w`×`h` at `hz` with
/// `scale_percent` Windows DPI scaling, plus `extras` more virtual monitors
/// beside it, and turns the PC's own screens off. Returns the GDI names of the
/// main monitor and of each extra one.
pub fn show_with(w: u32, h: u32, hz: u32, scale_percent: u32, extras: &[Extra]) -> Result<(String, Vec<String>)> {
    let dev = Device::find().context("the virtual display driver is not installed")?;
    let count = 1 + extras.len().min(3);
    let extras = &extras[..count - 1];
    let mut wanted = vec![(w, h)];
    wanted.extend(extras.iter().map(|e| (e.w, e.h)));
    if let Ok(xml) = std::fs::read_to_string(settings_path()) {
        // Keep sizes asked for earlier so switching back needs no restart.
        wanted.extend(sizes_in(&xml).into_iter().filter(|s| !STANDARD.contains(s)).take(16));
    }
    let listed = std::fs::read_to_string(settings_path())
        .map(|x| x.contains(RATES) && count_in(&x) == count && wanted[..count].iter().all(|s| sizes_in(&x).contains(s)))
        .unwrap_or(false);
    if !listed {
        write_settings(&wanted, count)?;
        if dev.enabled() {
            // The driver reads its sizes and monitor count when it starts.
            dev.set_enabled(false)?;
            wait_for(Duration::from_secs(5), || !dev.enabled() && virtual_path(QDC_ALL_PATHS).is_none());
        }
    }
    let was_on = dev.enabled();
    if !was_on {
        dev.set_enabled(true)?;
    }
    let enough = || virtual_paths(QDC_ALL_PATHS).len() >= count;
    let mut appeared = wait_for(Duration::from_secs(if was_on { 3 } else { 10 }), enough);
    if !appeared {
        // Caught halfway through switching (or just installed): start it again.
        info!("virtual display: starting it again ({})", dev.status());
        let _ = dev.set_enabled(false);
        wait_for(Duration::from_secs(5), || !dev.enabled());
        std::thread::sleep(Duration::from_millis(500));
        dev.set_enabled(true)?;
        appeared = wait_for(Duration::from_secs(10), enough);
    }
    if !appeared && count > 1 && virtual_path(QDC_ALL_PATHS).is_some() {
        // Fewer monitors than asked for: carry on with the main one.
        warn!("virtual display: only {} of {count} monitors appeared", virtual_paths(QDC_ALL_PATHS).len());
        appeared = true;
    }
    if !appeared {
        warn!("virtual display: device {}; screens Windows knows: {}", dev.status(), describe_targets());
        let _ = reg_set(STATE_KEY, "DisplayFailed", "the virtual monitor did not appear");
        let _ = dev.set_enabled(false);
        bail!("the virtual monitor did not appear");
    }
    let all = virtual_paths(QDC_ALL_PATHS);
    let wanted_paths = &all[..count.min(all.len())];
    let ids: Vec<u32> = wanted_paths.iter().map(|p| p.targetInfo.id).collect();
    let only_these = |paths: &[DISPLAYCONFIG_PATH_INFO]| {
        paths.len() == ids.len() && paths.iter().all(|p| is_virtual(p) && ids.contains(&p.targetInfo.id))
    };
    if !query(QDC_ONLY_ACTIVE_PATHS).map(|p| only_these(&p)).unwrap_or(false) {
        activate_only(wanted_paths)?;
        wait_for(Duration::from_secs(3), || query(QDC_ONLY_ACTIVE_PATHS).map(|p| only_these(&p)).unwrap_or(false));
    }
    let active = virtual_paths(QDC_ONLY_ACTIVE_PATHS);
    let main = active.first().context("the virtual monitor is not active")?;
    let name = gdi_name(main).context("no name for the virtual monitor")?;
    if !super::display::set_exact(&name, w, h, hz) {
        warn!("virtual display: {w}x{h} not accepted");
    }
    set_scale(main, scale_percent);
    let mut extra_names = Vec::new();
    for (e, p) in extras.iter().zip(active.iter().skip(1)) {
        let Some(n) = gdi_name(p) else { continue };
        if !super::display::set_exact(&n, e.w, e.h, e.hz) {
            warn!("virtual display {n}: {}x{} not accepted", e.w, e.h);
        }
        set_scale(p, e.scale_percent);
        extra_names.push(n);
    }
    if !extra_names.is_empty() {
        // The main monitor at 0, 0 holds the taskbar; the others sit where the Mac's screens do.
        let mut places = vec![(name.clone(), 0, 0)];
        places.extend(extra_names.iter().zip(extras).map(|(n, e)| (n.clone(), e.x, e.y)));
        super::display::arrange(&places);
    }
    let now_hz = super::display::current_hz(&name).unwrap_or(0);
    info!(
        "virtual display on: {name} at {w}x{h}, {now_hz} Hz, scale {}%{}",
        scale_percent.max(100),
        if extra_names.is_empty() { String::new() } else { format!(", and {}", extra_names.join(", ")) }
    );
    let _ = reg_set(STATE_KEY, "DisplayWorked", &format!("{w}x{h} at {now_hz} Hz"));
    Ok((name, extra_names))
}

/// Turns the virtual monitor off; Windows brings the PC's own screens back.
pub fn hide() {
    let Some(dev) = Device::find() else { return };
    if !dev.enabled() {
        return;
    }
    match dev.set_enabled(false) {
        Ok(()) => info!("virtual display off"),
        Err(e) => warn!("{e:#}"),
    }
    // From the console session, make sure some screen is on again.
    if wait_for(Duration::from_secs(2), || query(QDC_ONLY_ACTIVE_PATHS).map(|p| !p.is_empty()).unwrap_or(true)) {
        return;
    }
    unsafe {
        let _ = SetDisplayConfig(None, None, SDC_APPLY | SDC_USE_DATABASE_CURRENT);
    }
}

/// The GDI name (`\\.\DISPLAYn`) of the virtual monitor while it is active.
pub fn active_name() -> Option<String> {
    gdi_name(&virtual_path(QDC_ONLY_ACTIVE_PATHS)?)
}

/// For the health report: is the driver installed, and has it worked here.
pub fn health() -> serde_json::Value {
    let dev = Device::find();
    serde_json::json!({
        "bundled": DRIVER_VERSION,
        "installed": reg_get(STATE_KEY, "DisplayDriver"),
        "last_worked": reg_get(STATE_KEY, "DisplayWorked"),
        "failed": reg_get(STATE_KEY, "DisplayFailed"),
        "device": dev.as_ref().map(|d| d.status()),
        "on": dev.as_ref().is_some_and(|d| d.enabled()),
        "files": dir().join("MttVDD.dll").exists(),
    })
}

/// Whether the virtual monitor is switched on (a session is using it).
pub fn is_on() -> bool {
    Device::find().is_some_and(|d| d.enabled())
}
