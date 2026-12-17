//! Glide for Linux: the GNOME app (GTK 4 and libadwaita). It reaches other
//! computers through `glide-client` and manages this computer's sharing
//! service (`glide`, the host) through its control socket.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Glide for Linux only runs on Linux.");
}

#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod editor;
#[cfg(target_os = "linux")]
mod home;
#[cfg(target_os = "linux")]
mod http;
#[cfg(target_os = "linux")]
mod prefs;
#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod sharing;
#[cfg(target_os = "linux")]
mod store;
#[cfg(target_os = "linux")]
mod testmode;
#[cfg(target_os = "linux")]
mod update;
#[cfg(target_os = "linux")]
mod wake;
#[cfg(all(target_os = "linux", feature = "openh264"))]
mod yuv;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    app::run()
}
