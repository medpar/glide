//! Keeps the Mac's screen on while someone is connected: a sleeping display
//! sends no frames, and a Mac that sleeps drops the session.

use objc2_core_foundation::CFString;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: &CFString, level: u32, name: &CFString, id: *mut u32) -> i32;
    fn IOPMAssertionDeclareUserActivity(name: &CFString, kind: u32, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// Held for the session.
pub struct Awake {
    ids: Vec<u32>,
}

impl Awake {
    /// Wakes the display, as a key press would, and keeps it on.
    pub fn new() -> Awake {
        const LEVEL_ON: u32 = 255; // kIOPMAssertionLevelOn
        const USER_ACTIVE_LOCAL: u32 = 0; // kIOPMUserActiveLocal
        let name = CFString::from_static_str("Glide: someone is connected to this Mac");
        let mut ids = Vec::new();
        let mut id = 0u32;
        // SAFETY: valid strings and out-pointer; every assertion taken is released on drop.
        unsafe {
            if IOPMAssertionDeclareUserActivity(&name, USER_ACTIVE_LOCAL, &mut id) == 0 {
                ids.push(id);
            }
            if IOPMAssertionCreateWithName(&CFString::from_static_str("PreventUserIdleDisplaySleep"), LEVEL_ON, &name, &mut id) == 0 {
                ids.push(id);
            }
        }
        Awake { ids }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        for &id in &self.ids {
            // SAFETY: an assertion this process took.
            unsafe { IOPMAssertionRelease(id) };
        }
    }
}
