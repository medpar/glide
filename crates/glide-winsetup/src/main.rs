//! GlideConnectSetup.exe: installs Glide Connect, the Windows app, for the
//! person running it; updates it in place; uninstalls it (setup.rs).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg_attr(not(windows), allow(dead_code))]
mod payload;
#[cfg(windows)]
mod setup;

#[cfg(windows)]
fn main() {
    std::process::exit(setup::run());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Glide Connect's setup runs on Windows.");
    std::process::exit(2);
}
