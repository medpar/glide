//! The PC's own keyboard during a session: Ctrl pressed three times there
//! ends it (`gesture::CtrlTaps`). Raw input tells the PC's keyboards from the
//! keys Glide types for the viewer, which come from no device, and it delays
//! no key, as a keyboard hook would.

use super::desktop;
use crate::gesture::CtrlTaps;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LCONTROL, VK_RCONTROL};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE,
    RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, RI_KEY_BREAK, RegisterClassW, WM_INPUT, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::w;

/// Stops watching when dropped.
pub struct Watcher {
    stop: Arc<AtomicBool>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Calls `on_taps` each time Ctrl is pressed three times on the PC's own keyboard.
pub fn spawn(on_taps: impl Fn() + Send + Sync + 'static) -> Watcher {
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let on_taps: Arc<dyn Fn() + Send + Sync> = Arc::new(on_taps);
    let _ = std::thread::Builder::new().name("local keys".into()).spawn(move || {
        let (mut logged, mut last_error) = (false, String::new());
        while !s.load(Ordering::Relaxed) {
            // A window on the desktop that has the keyboard, made again by a
            // new thread after it changes (locking, unlocking): a thread with
            // a window can't move to another desktop.
            let (s2, f) = (s.clone(), on_taps.clone());
            let watched = std::thread::Builder::new()
                .name("local keys".into())
                .spawn(move || watch(&s2, &*f))
                .map_err(|e| e.to_string())
                .and_then(|t| t.join().unwrap_or_else(|_| Err("panicked".into())));
            match watched {
                Ok(()) if !logged => {
                    info!("local keys: Ctrl pressed three times on this PC ends the session");
                    logged = true;
                }
                Ok(()) => {}
                Err(e) => {
                    if e != last_error {
                        warn!("local keys: {e}");
                        last_error = e;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
            }
        }
    });
    Watcher { stop }
}

/// Watches until `stop` or until another desktop has the keyboard; an error
/// if it couldn't watch at all.
fn watch(stop: &AtomicBool, on_taps: &(dyn Fn() + Send + Sync)) -> Result<(), String> {
    let desk = desktop::attach_input_desktop();
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: w!("GlideLocalKeys"), ..Default::default() };
        RegisterClassW(&class);
        // Hidden: never shown, and not in the taskbar.
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("GlideLocalKeys"),
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            return Err(format!("no window on {desk:?}"));
        };
        let keyboard = |flags, target| RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x06, dwFlags: flags, hwndTarget: target };
        if let Err(e) = RegisterRawInputDevices(&[keyboard(RIDEV_INPUTSINK, hwnd)], size_of::<RAWINPUTDEVICE>() as u32) {
            let _ = DestroyWindow(hwnd);
            return Err(format!("raw input unavailable on {desk:?}: {e}"));
        }
        let mut taps = CtrlTaps::default();
        let mut msg = MSG::default();
        let mut checked = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let _ = MsgWaitForMultipleObjects(None, false, 500, QS_ALLINPUT);
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_INPUT {
                    if let Some((ctrl, down)) = own_key(HRAWINPUT(msg.lParam.0 as _)) {
                        if taps.key(ctrl, down, Instant::now()) {
                            info!("local keys: Ctrl pressed three times on this PC");
                            on_taps();
                        }
                    }
                }
                DispatchMessageW(&msg);
            }
            if checked.elapsed().as_millis() >= 1000 {
                checked = Instant::now();
                if desktop::input_desktop_name() != desk {
                    break;
                }
            }
        }
        let _ = RegisterRawInputDevices(&[keyboard(RIDEV_REMOVE, HWND::default())], size_of::<RAWINPUTDEVICE>() as u32);
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

/// A key from one of the PC's keyboards: whether it's Ctrl, and whether it
/// went down. None for keys Glide typed (no device) and anything else.
unsafe fn own_key(h: HRAWINPUT) -> Option<(bool, bool)> {
    let header = size_of::<RAWINPUTHEADER>() as u32;
    // RAWINPUT holds pointer-sized fields: an aligned buffer.
    let mut buf = [0u64; 8];
    let mut size = size_of_val(&buf) as u32;
    let n = unsafe { GetRawInputData(h, RID_INPUT, Some(buf.as_mut_ptr().cast()), &mut size, header) };
    if n == u32::MAX || (n as usize) < size_of::<RAWINPUTHEADER>() {
        return None;
    }
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEKEYBOARD.0 || raw.header.hDevice.is_invalid() {
        return None;
    }
    let kb = unsafe { raw.data.keyboard };
    // 0xFF: the fake keys some keyboards send around others.
    if kb.VKey == 0xFF {
        return None;
    }
    let ctrl = [VK_CONTROL.0, VK_LCONTROL.0, VK_RCONTROL.0].contains(&kb.VKey);
    let down = (kb.Flags as u32) & (RI_KEY_BREAK as u32) == 0;
    Some((ctrl, down))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
