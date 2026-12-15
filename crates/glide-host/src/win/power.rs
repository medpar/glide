//! Keeps the PC reachable from the Mac: it stays on when the lid is closed and
//! doesn't fall asleep when idle (the screen may still turn off). The lid
//! setting Windows had before is kept so uninstalling puts it back.

use tracing::{info, warn};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::System::Power::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemServices::{GUID_LIDCLOSE_ACTION, GUID_SYSTEM_BUTTON_SUBGROUP};
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
use windows::core::{GUID, HSTRING, PWSTR};

const STATE_KEY: &str = r"SOFTWARE\Glide";
/// Lid close action "Do nothing".
const DO_NOTHING: u32 = 0;

fn saved(name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(STATE_KEY), &HSTRING::from(name), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut size))
            .ok()
            .ok()?;
    }
    Some(v)
}

fn save(name: &str, v: u32) {
    unsafe {
        let mut h = HKEY::default();
        if RegCreateKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(STATE_KEY), None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut h, None).is_ok() {
            let _ = RegSetValueExW(h, &HSTRING::from(name), None, REG_DWORD, Some(&v.to_le_bytes()));
            let _ = RegCloseKey(h);
        }
    }
}

fn with_active_scheme(f: impl FnOnce(&GUID)) {
    unsafe {
        let mut scheme: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut scheme).is_err() || scheme.is_null() {
            warn!("power: no active scheme");
            return;
        }
        f(&*scheme);
        let _ = PowerSetActiveScheme(None, Some(scheme));
        let _ = LocalFree(Some(HLOCAL(scheme as _)));
    }
}

fn lid_actions(scheme: &GUID) -> (u32, u32) {
    let (mut ac, mut dc) = (1u32, 1u32);
    unsafe {
        let _ = PowerReadACValueIndex(None, Some(scheme), Some(&GUID_SYSTEM_BUTTON_SUBGROUP), Some(&GUID_LIDCLOSE_ACTION), &mut ac);
        let _ = PowerReadDCValueIndex(None, Some(scheme), Some(&GUID_SYSTEM_BUTTON_SUBGROUP), Some(&GUID_LIDCLOSE_ACTION), &mut dc);
    }
    (ac, dc)
}

fn set_lid_actions(scheme: &GUID, ac: u32, dc: u32) {
    unsafe {
        let a = PowerWriteACValueIndex(None, scheme, Some(&GUID_SYSTEM_BUTTON_SUBGROUP), Some(&GUID_LIDCLOSE_ACTION), ac);
        let d = PowerWriteDCValueIndex(None, scheme, Some(&GUID_SYSTEM_BUTTON_SUBGROUP), Some(&GUID_LIDCLOSE_ACTION), dc);
        if a.is_err() || d != 0 {
            warn!("power: the lid setting could not be changed ({a:?}, {d})");
        }
    }
}

/// Closing the lid does nothing, plugged in or on battery.
pub fn keep_on_with_lid_closed() {
    with_active_scheme(|scheme| {
        let (ac, dc) = lid_actions(scheme);
        if (ac, dc) == (DO_NOTHING, DO_NOTHING) {
            return;
        }
        if saved("LidActionAC").is_none() {
            save("LidActionAC", ac);
            save("LidActionDC", dc);
        }
        set_lid_actions(scheme, DO_NOTHING, DO_NOTHING);
        let now = lid_actions(scheme);
        info!("power: closing the lid now keeps the PC on (was {ac}/{dc}, now {}/{})", now.0, now.1);
    });
}

/// For the health report: the lid action now (0 = do nothing), the one Windows
/// had before Glide, and whether the PC uses Modern Standby.
pub fn health() -> serde_json::Value {
    let mut lid = None;
    unsafe {
        let mut scheme: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut scheme).is_ok() && !scheme.is_null() {
            lid = Some(lid_actions(&*scheme));
            let _ = LocalFree(Some(HLOCAL(scheme as _)));
        }
    }
    let mut caps = SYSTEM_POWER_CAPABILITIES::default();
    let have_caps = unsafe { GetPwrCapabilities(&mut caps) };
    let mut status = SYSTEM_POWER_STATUS::default();
    let have_status = unsafe { GetSystemPowerStatus(&mut status) }.is_ok();
    serde_json::json!({
        "lid_plugged_in": lid.map(|l| l.0),
        "lid_on_battery": lid.map(|l| l.1),
        "lid_before_glide": saved("LidActionAC").zip(saved("LidActionDC")),
        "lid_present": have_caps.then_some(caps.LidPresent),
        "modern_standby": have_caps.then_some(caps.AoAc),
        "plugged_in": have_status.then_some(status.ACLineStatus == 1),
        "battery_percent": (have_status && status.BatteryLifePercent <= 100).then_some(status.BatteryLifePercent),
    })
}

/// Puts back the lid setting Windows had before Glide.
pub fn restore_lid() {
    let (Some(ac), Some(dc)) = (saved("LidActionAC"), saved("LidActionDC")) else { return };
    with_active_scheme(|scheme| set_lid_actions(scheme, ac, dc));
}

/// Holds a "system required" request for the life of the service, so the PC
/// doesn't sleep while idle and stays reachable (the screen can still turn off).
pub fn stay_awake() {
    let reason: Vec<u16> = "Glide keeps this PC reachable from your Mac".encode_utf16().chain(Some(0)).collect();
    let reason = Box::leak(reason.into_boxed_slice());
    let ctx = REASON_CONTEXT {
        Version: 0,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
    };
    match unsafe { PowerCreateRequest(&ctx) } {
        Ok(h) => match unsafe { PowerSetRequest(h, PowerRequestSystemRequired) } {
            // The handle stays open: the request lasts as long as the service.
            Ok(()) => info!("power: the PC stays awake while Glide runs"),
            Err(e) => warn!("power: {e}"),
        },
        Err(e) => warn!("power: {e}"),
    }
}
