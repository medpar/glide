//! Input desktop tracking (Default / Winlogon), session state, SAS and keep-awake.

use glide_core::DesktopState;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::System::StationsAndDesktops::*;
use windows::core::{PWSTR, s, w};

/// Attach the calling thread to whatever desktop currently receives input.
/// Returns the desktop name ("Default", "Winlogon", ...).
pub fn attach_input_desktop() -> Option<String> {
    unsafe {
        let desk = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x10000000)).ok()?;
        let name = desktop_name(desk);
        if SetThreadDesktop(desk).is_err() {
            let _ = CloseDesktop(desk);
            return None;
        }
        // The previous thread desktop handle is intentionally leaked: closing a
        // desktop still assigned to a thread fails anyway.
        name
    }
}

pub fn input_desktop_name() -> Option<String> {
    unsafe {
        let desk = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0001 /* READOBJECTS */)).ok()?;
        let n = desktop_name(desk);
        let _ = CloseDesktop(desk);
        n
    }
}

unsafe fn desktop_name(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

pub fn current_session() -> u32 {
    let mut sid = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(std::process::id(), &mut sid);
    }
    sid
}

fn session_string(session: u32, class: WTS_INFO_CLASS) -> Option<String> {
    unsafe {
        let mut buf = PWSTR::null();
        let mut bytes = 0u32;
        WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), session, class, &mut buf, &mut bytes).ok()?;
        let s = buf.to_string().ok();
        WTSFreeMemory(buf.0 as *mut _);
        s
    }
}

pub fn session_user(session: u32) -> String {
    session_string(session, WTSUserName).unwrap_or_default()
}

fn session_locked(session: u32) -> Option<bool> {
    unsafe {
        let mut buf = PWSTR::null();
        let mut bytes = 0u32;
        WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), session, WTSSessionInfoEx, &mut buf, &mut bytes).ok()?;
        let info = &*(buf.0 as *const WTSINFOEXW);
        let flags = if info.Level == 1 { Some(info.Data.WTSInfoExLevel1.SessionFlags) } else { None };
        WTSFreeMemory(buf.0 as *mut _);
        flags.map(|f| f == WTS_SESSIONSTATE_LOCK as i32)
    }
}

/// Session-level state as seen from another session (the service).
pub fn state_for(session: u32) -> DesktopState {
    if session_user(session).is_empty() {
        DesktopState::SignedOut
    } else if session_locked(session).unwrap_or(false) {
        DesktopState::Locked
    } else {
        DesktopState::Normal
    }
}

pub fn state() -> DesktopState {
    let session = current_session();
    if session_user(session).is_empty() {
        return DesktopState::SignedOut;
    }
    let locked = session_locked(session).unwrap_or(false);
    match input_desktop_name().as_deref() {
        Some(n) if n.eq_ignore_ascii_case("Default") && !locked => DesktopState::Normal,
        _ if locked => DesktopState::Locked,
        Some(_) => DesktopState::Secure,
        None => DesktopState::Secure,
    }
}

/// Ctrl+Alt+Del. Windows only takes it from a service running as SYSTEM, with
/// the SoftwareSASGeneration policy allowing services (set by the installer).
pub fn send_sas() {
    unsafe {
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let lib = match LoadLibraryW(w!("sas.dll")) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("Ctrl+Alt+Del unavailable: {e}");
                return;
            }
        };
        match GetProcAddress(lib, s!("SendSAS")) {
            Some(f) => {
                let f: extern "system" fn(i32) = std::mem::transmute(f);
                f(0);
                tracing::info!("sent Ctrl+Alt+Del");
            }
            None => tracing::warn!("Ctrl+Alt+Del unavailable: no SendSAS"),
        }
    }
}

pub fn keep_awake(on: bool) {
    unsafe {
        if on {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}
