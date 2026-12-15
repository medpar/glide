//! Glide Camera: a Media Foundation media source for Windows 11 virtual
//! cameras (`MFCreateVirtualCamera`). Windows' Frame Server loads this DLL
//! for every app that opens the camera, and it serves the pictures the
//! Glide agent decoded from the Mac's camera (`ring`), or black while the
//! Mac isn't sending.
//!
//! It runs inside Frame Server, so a crash here would take every camera on
//! the PC with it: nothing in this crate may panic, and every COM method
//! returns an error instead.

pub mod ring;

#[cfg(windows)]
mod activate;
#[cfg(windows)]
mod source;
#[cfg(windows)]
mod stream;

/// The media source's COM class, registered under HKLM by glide.exe.
pub const CLSID: u128 = 0xf030c876_eef8_4e5c_ae39_c7aa1d8874e8;

#[cfg(windows)]
mod exports {
    use crate::activate::Factory;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, S_FALSE, S_OK};
    use windows::Win32::System::Com::IClassFactory;
    use windows_core::{GUID, HRESULT, Interface};

    /// Objects alive in this DLL; Frame Server unloads it only at zero.
    pub(crate) static LIVE: AtomicIsize = AtomicIsize::new(0);

    #[unsafe(no_mangle)]
    extern "system" fn DllGetClassObject(clsid: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() || clsid.is_null() || iid.is_null() {
            return E_POINTER;
        }
        unsafe { *out = std::ptr::null_mut() };
        if unsafe { *clsid } != GUID::from_u128(crate::CLSID) {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory.into();
        unsafe { factory.query(iid, out) }
    }

    #[unsafe(no_mangle)]
    extern "system" fn DllCanUnloadNow() -> HRESULT {
        if LIVE.load(Ordering::Acquire) == 0 { S_OK } else { S_FALSE }
    }
}
