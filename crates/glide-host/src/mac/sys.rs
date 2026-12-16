//! Small pieces of macOS that the objc2 crates don't cover: privacy
//! permissions, the session's lock state, names and versions, and the
//! keyboard's type.

use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use std::ffi::{CStr, c_char, c_void};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: *const c_void;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn LMGetKbdType() -> u8;
    fn KBGetLayoutType(keyboard_type: i16) -> u32;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    /// The task's own port; C's mach_task_self() reads it.
    static mach_task_self_: u32;
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
    fn IOServiceOpen(service: u32, owning_task: u32, kind: u32, connect: *mut u32) -> i32;
    fn IOServiceClose(connect: u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOHIDGetModifierLockState(handle: u32, selector: i32, state: *mut bool) -> i32;
    fn IOHIDSetModifierLockState(handle: u32, selector: i32, state: bool) -> i32;
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyComputerName(store: *const c_void, encoding: *mut u32) -> *const c_void;
}

/// Screen & System Audio Recording, as macOS has granted it to this process
/// (or to the app it belongs to).
pub fn screen_capture_allowed() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Accessibility, which posting keyboard and mouse events needs.
pub fn accessibility_allowed() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Asks macOS for both permissions: it shows its own prompts, naming this
/// app ("Glide Host"), once each.
pub fn request_permissions() {
    unsafe {
        if !CGPreflightScreenCaptureAccess() {
            CGRequestScreenCaptureAccess();
        }
        let key: &CFString = &*(kAXTrustedCheckOptionPrompt as *const CFString);
        let options = CFDictionary::<CFString, CFType>::from_slices(&[key], &[CFBoolean::new(true).as_ref()]);
        AXIsProcessTrustedWithOptions(CFRetained::as_ptr(&options).as_ptr() as *const c_void);
    }
}

/// Whether the user's session is locked or not in front (another user's
/// session, or the login window, has the screen).
pub fn session_locked() -> bool {
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return true;
    }
    // SAFETY: a CFDictionary we own (Copy rule).
    let dict: CFRetained<CFDictionary<CFString, CFType>> =
        unsafe { CFRetained::from_raw(std::ptr::NonNull::new_unchecked(dict as *mut _)) };
    let flag = |name: &str| -> Option<bool> {
        let key = CFString::from_str(name);
        let value = dict.get(&key)?;
        value.downcast_ref::<CFBoolean>().map(|b| b.as_bool())
    };
    flag("CGSSessionScreenIsLocked") == Some(true) || flag("kCGSSessionOnConsoleKey") == Some(false)
}

/// "macOS 15.2", as every Glide end names this system (glide_core::platform).
pub fn os_name() -> String {
    let v = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
    if v.patchVersion > 0 {
        format!("macOS {}.{}.{}", v.majorVersion, v.minorVersion, v.patchVersion)
    } else {
        format!("macOS {}.{}", v.majorVersion, v.minorVersion)
    }
}

/// The name people gave this Mac in System Settings › General › Sharing.
pub fn computer_name() -> String {
    let name = unsafe { SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut()) };
    if name.is_null() {
        return crate::server::host_name();
    }
    // SAFETY: a CFString we own (Copy rule).
    let name: CFRetained<CFString> = unsafe { CFRetained::from_raw(std::ptr::NonNull::new_unchecked(name as *mut _)) };
    name.to_string()
}

/// The signed-in user's short name.
pub fn user_name() -> String {
    // SAFETY: getpwuid returns a pointer into static storage or null.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        }
    }
    std::env::var("USER").unwrap_or_default()
}

/// The user's login shell, from the user database (launchd may not set SHELL).
pub fn login_shell() -> Option<String> {
    // SAFETY: as above.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_shell.is_null() {
            return None;
        }
        let shell = CStr::from_ptr((*pw).pw_shell as *const c_char).to_string_lossy().into_owned();
        (!shell.is_empty()).then_some(shell)
    }
}

/// The keyboard type of the last keyboard used, and whether it is ISO (the
/// key left of 1 and the one beside left shift then swap codes).
pub fn keyboard() -> (u8, bool) {
    const ISO: u32 = u32::from_be_bytes(*b"ISO ");
    let kind = unsafe { LMGetKbdType() };
    (kind, unsafe { KBGetLayoutType(kind as i16) } == ISO)
}

/// Turns Caps Lock on or off. The lock lives in the keyboard driver, which
/// key events don't reach, so this asks the driver itself.
pub fn set_caps_lock(on: bool) {
    const PARAM_CONNECT: u32 = 1; // kIOHIDParamConnectType
    const CAPS_LOCK: i32 = 1; // kIOHIDCapsLockState
    // SAFETY: IOKit calls with valid out-pointers; every handle opened is released.
    unsafe {
        let service = IOServiceGetMatchingService(0, IOServiceMatching(c"IOHIDSystem".as_ptr()));
        if service == 0 {
            return;
        }
        let mut connect = 0u32;
        if IOServiceOpen(service, mach_task_self_, PARAM_CONNECT, &mut connect) == 0 {
            let mut state = false;
            if IOHIDGetModifierLockState(connect, CAPS_LOCK, &mut state) == 0 && state != on {
                IOHIDSetModifierLockState(connect, CAPS_LOCK, on);
            }
            IOServiceClose(connect);
        }
        IOObjectRelease(service);
    }
}
