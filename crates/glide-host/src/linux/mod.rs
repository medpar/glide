//! Linux host: a systemd user service that shows the user's GNOME desktop on
//! Wayland. It captures and injects input through GNOME's remote desktop
//! interfaces (Mutter's ScreenCast and RemoteDesktop over D-Bus, pictures
//! over PipeWire), which GNOME grants the user's own programs without
//! asking. With nobody signed in at the computer (a server, a VM), it starts
//! a GNOME Shell without screens and shows virtual monitors instead.

mod adapters;
mod audio;
mod capture;
mod clipboard;
mod desk;
mod desktop;
mod encode;
mod engine;
mod gst;
mod http;
mod input;
mod mutter;
mod notify;
mod placeholder;
mod pw;
mod update;

use crate::control::Extra;
use crate::engine::Backend;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const HELP: &str = "\
Glide host for Linux: shares this computer's GNOME desktop (Wayland).

  glide --service             run the sharing service (glide-host.service)
  glide --status              show the service's state as JSON
  glide --set-password        set the password, read from stdin
  glide --set-relay URL       use another relay
  glide --allow-new-devices on|off
  glide --disconnect          end the open session
  glide --check-update        have the service look for an update now
  glide --self-update         look for an update and install it
  glide --console [--synthetic] [--config PATH] [--relay URL] [--password PW]
                              run a host in the foreground (tests)
  glide --version

Turn sharing on with: systemctl --user enable --now glide-host.service

Servers and VMs without a monitor, or nobody signed in: the service starts
GNOME Shell itself without screens (gnome-shell --headless) and shows each
viewer a virtual monitor the size of their window. That needs GNOME Shell 46
or later, PipeWire, WirePlumber and the user's session bus, and the user's
services running without a sign-in:

  sudo apt install gnome-shell pipewire wireplumber dbus-user-session
  sudo loginctl enable-linger $USER

When someone signs in at the computer as this user, that shell stops and
their own session is shown instead. Other desktops (X11, KDE…) aren't
supported: Glide needs GNOME on Wayland.
";

/// Set by the real host for the helper processes it starts (SSH, files):
/// they use the desktop's clipboard and file manager.
const REAL_HOST: &str = "GLIDE_LINUX_DESKTOP";

pub fn main(args: &[String]) -> anyhow::Result<()> {
    let paths = paths();
    match args.get(1).map(String::as_str) {
        Some("--service") => {
            // --synthetic streams a test pattern instead of the desktop.
            let synthetic = args.iter().any(|a| a == "--synthetic");
            // The backend first: it sets the environment before any thread starts.
            let (backend, desktop): (Arc<dyn Backend>, _) = if synthetic {
                (Arc::new(crate::synthetic::SyntheticBackend), None)
            } else {
                let real = real_backend();
                let desktop = real.desktop.clone();
                (real, Some(desktop))
            };
            let updater = update::spawn_checker(paths.socket.clone());
            crate::service::run(&paths, backend, Arc::new(LinuxExtra { desktop, updater }))
        }
        Some("--self-update") => update::self_update(&paths.config),
        Some("--help" | "-h" | "help") => {
            print!("{HELP}");
            Ok(())
        }
        _ => match crate::control::cli(args, &paths.socket) {
            Some(result) => result,
            None => {
                eprint!("{HELP}");
                Ok(())
            }
        },
    }
}

/// The service's files, where the XDG base directories put them: settings in
/// ~/.config/glide, the control socket in the session's runtime folder, logs
/// in ~/.local/state/glide.
fn paths() -> crate::service::Paths {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let xdg = |var: &str, fallback: &str| std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(fallback));
    let config = xdg("XDG_CONFIG_HOME", ".config").join("glide");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).map(|p| p.join("glide")).unwrap_or_else(|| config.clone());
    crate::service::Paths { config: config.join("host.json"), socket: runtime.join("control.sock"), logs: xdg("XDG_STATE_HOME", ".local/state").join("glide") }
}

fn real_backend() -> Arc<engine::LinuxBackend> {
    // SAFETY: called before the service or the console host starts a thread.
    unsafe { std::env::set_var(REAL_HOST, "1") };
    Arc::new(engine::LinuxBackend { desktop: desktop::Desktop::start() })
}

pub fn backend() -> anyhow::Result<Arc<dyn Backend>> {
    Ok(real_backend())
}

fn real_host() -> bool {
    std::env::var_os(REAL_HOST).is_some()
}

/// The desktop's clipboard and file manager for file transfer, in the real
/// host's files helper; None keeps the plain folders the synthetic host uses.
pub fn desk() -> Option<Arc<dyn crate::files::Desk>> {
    real_host().then(|| Arc::new(desk::LinuxDesk::new()) as Arc<dyn crate::files::Desk>)
}

/// This computer's network adapters for Wake on LAN, in the real host; None
/// keeps the synthetic host's made-up adapter.
pub fn wake_adapters() -> Option<Vec<glide_core::WakeAdapter>> {
    real_host().then(adapters::list)
}

/// What the Linux service adds to its status: why it can't show the desktop
/// (`problem`) and the updater's state (`update`); and `check_update`.
struct LinuxExtra {
    desktop: Option<Arc<desktop::Desktop>>,
    updater: Arc<update::Updater>,
}

impl Extra for LinuxExtra {
    fn status(&self) -> Value {
        json!({
            "problem": self.desktop.as_ref().and_then(|d| d.problem()),
            "update": self.updater.state(),
        })
    }

    fn handle(&self, _host: &crate::server::Host, req: &Value) -> Option<anyhow::Result<()>> {
        match req["cmd"].as_str() {
            Some("check_update") => {
                self.updater.check_soon();
                Some(Ok(()))
            }
            _ => None,
        }
    }
}
