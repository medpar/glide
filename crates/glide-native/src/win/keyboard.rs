//! The keyboard goes to the PC while a session window is in front: a
//! low-level hook (installed only then) takes every key before Windows acts
//! on it, so the Windows key, Alt+Tab, Alt+F4 and the rest reach the PC
//! rather than this computer. Ctrl+Alt+Del and Win+L stay with Windows; the
//! session's menu sends Ctrl+Alt+Del.
//!
//! Keys travel as set-1 scancodes with 0x100 for the E0 prefix, as Windows
//! reports them. For a Mac, Ctrl and the Windows key swap, so Ctrl+C copies
//! there as it does here.

use super::Glide;
use glide_client::ffi::{glide_key, glide_lock_keys, glide_release_all, glide_text};
use glide_core::keys;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::{GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleHandleExW};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

/// To the hook thread: wParam 1 installs the hook, 0 removes it.
const WM_HOOK: u32 = WM_APP + 1;

struct Capture {
    glide: Arc<Glide>,
    hwnd: isize,
    swap: Arc<AtomicBool>,
    /// Keys the PC holds down, to let go of when the keyboard leaves.
    down: Vec<u16>,
    /// The first half of a UTF-16 surrogate pair typed as VK_PACKET.
    high: Option<u16>,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

fn capture_state() -> MutexGuard<'static, Option<Capture>> {
    CAPTURE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The hook's thread, which only runs its message loop: Windows calls the
/// hook there, and drops it if it takes too long.
fn hook_thread() -> u32 {
    static THREAD: OnceLock<u32> = OnceLock::new();
    *THREAD.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("glide-keyboard".into()).spawn(move || unsafe {
            let mut msg = MSG::default();
            // Gives the thread its message queue before anyone posts to it.
            let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
            let _ = tx.send(GetCurrentThreadId());
            let mut module = HMODULE::default();
            let _ = GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(hook as *const u16),
                &mut module,
            );
            let mut installed: Option<HHOOK> = None;
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message != WM_HOOK {
                    continue;
                }
                match (msg.wParam.0 != 0, installed) {
                    (true, None) => match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), Some(module.into()), 0) {
                        Ok(h) => installed = Some(h),
                        Err(e) => tracing::warn!("keyboard hook: {e}"),
                    },
                    (false, Some(h)) => {
                        let _ = UnhookWindowsHookEx(h);
                        installed = None;
                    }
                    _ => {}
                }
            }
        });
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    })
}

fn set_hook(on: bool) {
    let thread = hook_thread();
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, WM_HOOK, WPARAM(on as usize), LPARAM(0));
        }
    }
}

/// The keyboard goes to `glide`'s PC while `hwnd` is in front.
pub fn capture(glide: Arc<Glide>, hwnd: isize, swap: Arc<AtomicBool>) {
    let s = glide.get();
    if !s.is_null() {
        // Caps Lock and Num Lock as they are here.
        let on = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0 as i32) } & 1 != 0;
        unsafe { glide_lock_keys(s, on(VK_CAPITAL), on(VK_NUMLOCK)) };
    }
    let old = capture_state().replace(Capture { glide, hwnd, swap, down: Vec::new(), high: None });
    if let Some(old) = old {
        let_go(&old);
    }
    set_hook(true);
}

/// Stops sending `glide`'s PC the keyboard, letting go of the keys it holds.
pub fn release(glide: &Arc<Glide>) {
    let mut st = capture_state();
    if st.as_ref().is_some_and(|c| Arc::ptr_eq(&c.glide, glide)) {
        if let Some(c) = st.take() {
            let_go(&c);
        }
        drop(st);
        set_hook(false);
    }
}

fn let_go(c: &Capture) {
    let s = c.glide.get();
    if s.is_null() {
        return;
    }
    unsafe {
        for &sc in &c.down {
            glide_key(s, sc, false);
        }
        glide_release_all(s);
    }
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && forward(unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) }) {
        return LRESULT(1);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Sends the key to the PC; true when this computer shouldn't see it.
fn forward(k: &KBDLLHOOKSTRUCT) -> bool {
    let mut st = capture_state();
    let Some(c) = st.as_mut() else { return false };
    if unsafe { GetForegroundWindow() }.0 as isize != c.hwnd {
        return false;
    }
    let s = c.glide.get();
    if s.is_null() {
        return false;
    }
    let down = !k.flags.contains(LLKHF_UP);
    let vk = VIRTUAL_KEY(k.vkCode as u16);
    if vk == VK_PACKET {
        // Characters typed by an app (an on-screen keyboard, a password
        // manager) rather than keys: UTF-16 units in the scan code.
        if down {
            let unit = k.scanCode as u16;
            let text = match c.high.take() {
                None if (0xD800..0xDC00).contains(&unit) => {
                    c.high = Some(unit);
                    None
                }
                Some(high) => String::from_utf16(&[high, unit]).ok(),
                None => String::from_utf16(&[unit]).ok(),
            };
            if let Some(t) = text.and_then(|t| std::ffi::CString::new(t).ok()) {
                unsafe { glide_text(s, t.as_ptr()) };
            }
        }
        return true;
    }
    // AltGr: Windows adds a Ctrl press of its own (scan code 0x21D); the PC
    // does the same when it gets Right Alt.
    if k.scanCode & 0x200 != 0 {
        return true;
    }
    let extended = if k.flags.contains(LLKHF_EXTENDED) { 0x100 } else { 0 };
    let mut sc = match vk {
        // Some keyboards flag Right Shift as extended; set 1 has it plain.
        VK_RSHIFT => 0x36,
        _ => (k.scanCode & 0xFF) as u16 | extended,
    };
    if sc & 0xFF == 0 {
        // A key sent by an app with no scan code.
        let ex = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC_EX) };
        if ex & 0xFF == 0 {
            return false;
        }
        sc = (ex & 0xFF) as u16 | if matches!(ex >> 8, 0xE0 | 0xE1) { 0x100 } else { 0 };
    }
    if c.swap.load(Ordering::Relaxed) {
        sc = keys::swap_ctrl_meta(sc);
    }
    if down {
        if !c.down.contains(&sc) {
            c.down.push(sc);
        }
    } else {
        c.down.retain(|&d| d != sc);
    }
    unsafe { glide_key(s, sc, down) };
    // Lock keys toggle here too, so both computers keep the same state.
    !matches!(vk, VK_CAPITAL | VK_NUMLOCK | VK_SCROLL)
}
