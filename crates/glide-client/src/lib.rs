//! Glide client runtime. The macOS app drives it through the C ABI in `ffi`.

pub mod client;
pub mod ffi;
pub mod files;
pub mod tunnel;
