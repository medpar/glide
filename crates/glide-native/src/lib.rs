//! glide_native.dll: the native half of Glide for Windows (Glide Connect in its files).
//!
//! The C# app (windows/) draws the windows and keeps the list of PCs. This
//! library does everything on a session's hot path, so no frame, sound
//! sample or key press passes through managed code:
//!
//! - glide-client's C API (`glide_*`, see crates/glide-client/include/glide.h),
//!   exported as it is;
//! - `gn_*` (include/glide_native.h): a session's picture (Media Foundation
//!   hardware decoding, or OpenH264, drawn with Direct3D 11 into the window's
//!   SwapChainPanel), sound (WASAPI), keyboard (a low-level hook), pointer,
//!   cursor and clipboard; signed updates and a few system helpers.

pub use glide_client::ffi::*;

#[cfg(windows)]
mod win;
