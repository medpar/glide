//! The desktop the host shows: the user's own GNOME session when they're
//! signed in, else a GNOME Shell of our own with no screens (`--headless`),
//! whose screens are the virtual monitors the viewers ask for. That makes a
//! server or a VM without a monitor, or with nobody signed in, reachable.
//!
//! The headless shell needs the user's systemd instance and session bus
//! (`loginctl enable-linger`, dbus-user-session), PipeWire and WirePlumber.
//! It runs as its own user unit, so restarting the service (an update)
//! doesn't close the programs on it, and it stops as soon as the user signs
//! in at the computer, whose own session then takes over.

use super::mutter;
use anyhow::{Context, Result, bail};
use glide_core::{DesktopState, DisplayInfo, HostInfo, VERSION};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedObjectPath;

pub const NEEDS_GNOME: &str = "Glide needs GNOME on Wayland.";
const SHELL_UNIT: &str = "glide-headless-shell.service";

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// Looking at what runs.
    Starting,
    /// The user's GNOME session (or a shell already running) is there.
    Session,
    /// Our headless shell runs.
    Headless,
    /// Nothing Glide can show.
    Unsupported(String),
}

struct State {
    mode: Mode,
    info: HostInfo,
    locked: bool,
    shell: Option<Shell>,
}

enum Shell {
    Unit,
    Child(Child),
}

pub struct Desktop {
    st: Mutex<State>,
    /// Changes when the host's description does.
    generation: AtomicU64,
}

impl Desktop {
    /// Starts following the desktop on a thread of its own.
    pub fn start() -> Arc<Desktop> {
        let d = Arc::new(Desktop {
            st: Mutex::new(State { mode: Mode::Starting, info: basic_info(), locked: false, shell: None }),
            generation: AtomicU64::new(0),
        });
        let d2 = d.clone();
        let _ = std::thread::Builder::new().name("desktop".into()).spawn(move || supervise(&d2));
        d
    }

    pub fn host_info(&self) -> HostInfo {
        self.st.lock().unwrap().info.clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn mode(&self) -> Mode {
        self.st.lock().unwrap().mode.clone()
    }

    /// What keeps the host from showing the desktop, for the app.
    pub fn problem(&self) -> Option<String> {
        match &self.st.lock().unwrap().mode {
            Mode::Unsupported(why) => Some(why.clone()),
            _ => None,
        }
    }

    pub fn locked(&self) -> bool {
        self.st.lock().unwrap().locked
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        let mut st = self.st.lock().unwrap();
        let (before_info, before_mode) = (format!("{:?}", st.info), st.mode.clone());
        f(&mut st);
        if format!("{:?}", st.info) != before_info || st.mode != before_mode {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn basic_info() -> HostInfo {
    HostInfo {
        name: pretty_hostname().unwrap_or_else(crate::server::host_name),
        user: std::env::var("USER").unwrap_or_default(),
        os: os_name(),
        version: VERSION.into(),
        displays: vec![default_display()],
        active_display: 0,
        desktop: DesktopState::Normal,
    }
}

fn default_display() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: "Virtual display".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        scale_percent: 100,
        primary: true,
        modes: vec![(1920, 1080)],
    }
}

/// The name people gave the computer (Settings › About), else its host name.
fn pretty_hostname() -> Option<String> {
    let text = std::fs::read_to_string("/etc/machine-info").ok()?;
    let v = text.lines().find_map(|l| l.strip_prefix("PRETTY_HOSTNAME="))?;
    let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
    (!v.is_empty()).then_some(v)
}

/// "Ubuntu 24.04.1 LTS", from os-release.
pub fn os_name() -> String {
    let text = std::fs::read_to_string("/etc/os-release").or_else(|_| std::fs::read_to_string("/usr/lib/os-release")).unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "Linux".into())
}

/// A signed-in graphical session of this user, as logind lists it.
#[derive(Debug)]
struct Graphical {
    kind: String,
    desktop: String,
}

fn graphical_sessions(system: &Connection) -> Result<Vec<Graphical>> {
    let uid = unsafe { libc::getuid() };
    let manager = mutter::proxy(system, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager")?;
    let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> = manager.call("ListSessions", &())?;
    let mut out = Vec::new();
    for (_, owner, _, _, path) in sessions {
        if owner != uid {
            continue;
        }
        let s = mutter::proxy(system, "org.freedesktop.login1", path.as_str(), "org.freedesktop.login1.Session")?;
        let kind: String = s.get_property("Type").unwrap_or_default();
        let class: String = s.get_property("Class").unwrap_or_default();
        let state: String = s.get_property("State").unwrap_or_default();
        if matches!(kind.as_str(), "wayland" | "x11" | "mir") && class == "user" && state != "closing" {
            out.push(Graphical { kind, desktop: s.get_property("Desktop").unwrap_or_default() });
        }
    }
    Ok(out)
}

fn supervise(d: &Desktop) {
    // The service sets up logging after making the backend.
    std::thread::sleep(Duration::from_millis(200));
    let mut session_bus: Option<Connection> = None;
    let system = Connection::system().map_err(|e| warn!("no system bus: {e}")).ok();
    let mut started_at: Option<Instant> = None;
    let mut failures = 0u32;
    let mut retry_at = Instant::now();
    let mut last_logged = String::new();
    let mut log = |msg: String| {
        if msg != last_logged {
            info!("{msg}");
            last_logged = msg;
        }
    };
    loop {
        if session_bus.is_none() {
            session_bus = mutter::session_bus().map_err(|e| log(format!("desktop: no session bus ({e}); is dbus-user-session installed?"))).ok();
        }
        let Some(bus) = session_bus.clone() else {
            d.update(|st| st.mode = Mode::Unsupported(NEEDS_GNOME.into()));
            std::thread::sleep(Duration::from_secs(5));
            continue;
        };
        let graphical = system.as_ref().map(graphical_sessions).transpose().unwrap_or_else(|e| {
            log(format!("desktop: logind: {e:#}"));
            None
        });
        let user_session = graphical.as_ref().and_then(|g| g.first());
        // A headless shell from before the service restarted is still ours.
        if d.st.lock().unwrap().shell.is_none() && user_manager() && unit_active() {
            d.st.lock().unwrap().shell = Some(Shell::Unit);
        }
        let ours = d.st.lock().unwrap().shell.is_some();
        // The user signed in at the computer: their session takes over.
        if ours && user_session.is_some() {
            log("desktop: the user signed in; stopping the headless shell".into());
            stop_shell(d);
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        let mutter_up = mutter::available(&bus);
        if mutter_up {
            let mode = if ours || user_session.is_none() { Mode::Headless } else { Mode::Session };
            started_at = None;
            failures = 0;
            refresh(d, &bus, mode);
        } else if let Some(g) = user_session {
            let gnome_wayland = g.kind == "wayland" && g.desktop.to_ascii_lowercase().contains("gnome");
            if gnome_wayland {
                d.update(|st| st.mode = Mode::Starting);
            } else {
                log(format!("desktop: {} session of {:?}: unsupported", g.kind, g.desktop));
                d.update(|st| st.mode = Mode::Unsupported(NEEDS_GNOME.into()));
            }
        } else if ours {
            // Starting, stuck or dead. A shell that stopped answering for a
            // minute is restarted: nobody can reach the computer through it.
            let dead = shell_exited(d);
            let since = *started_at.get_or_insert_with(Instant::now);
            let stuck = since.elapsed() > Duration::from_secs(60);
            if dead || stuck {
                failures += 1;
                log(format!("desktop: the headless shell {}", if dead { "stopped" } else { "isn't answering" }));
                if stuck && !dead {
                    kill_shell(d);
                }
                stop_shell(d);
                started_at = None;
                retry_at = Instant::now() + Duration::from_secs((5 * failures as u64).min(60));
            }
        } else if Instant::now() >= retry_at {
            match start_shell(d, failures) {
                Ok(how) => {
                    log(format!("desktop: nobody is signed in at the computer; started a headless GNOME Shell ({how})"));
                    started_at = Some(Instant::now());
                    d.update(|st| st.mode = Mode::Starting);
                }
                Err(e) => {
                    log(format!("desktop: {e:#}"));
                    d.update(|st| st.mode = Mode::Unsupported(NEEDS_GNOME.into()));
                    retry_at = Instant::now() + Duration::from_secs(30);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(if mutter_up { 3 } else { 1 }));
    }
}

/// Reads the screens and the lock state.
fn refresh(d: &Desktop, bus: &Connection, mode: Mode) {
    let locked = screen_locked(bus);
    let displays = match mutter::monitors(bus) {
        Ok((_, monitors)) if !monitors.is_empty() => monitors
            .iter()
            .enumerate()
            .map(|(i, m)| DisplayInfo {
                id: i as u32,
                name: m.name.clone(),
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
                refresh_hz: m.refresh.round() as u32,
                scale_percent: (m.scale * 100.0).round() as u32,
                primary: m.primary,
                modes: m.modes.clone(),
            })
            .collect(),
        _ => vec![default_display()],
    };
    d.update(|st| {
        st.mode = mode;
        st.locked = locked;
        st.info.displays = displays;
        st.info.desktop = if locked { DesktopState::Locked } else { DesktopState::Normal };
    });
}

fn screen_locked(bus: &Connection) -> bool {
    mutter::proxy(bus, "org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver")
        .and_then(|p| p.call::<_, _, bool>("GetActive", &()))
        .unwrap_or(false)
}

/// Whether the user's systemd instance runs (it does under the service).
fn user_manager() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| std::path::Path::new(&d).join("systemd/private").exists())
}

fn start_shell(d: &Desktop, attempt: u32) -> Result<String> {
    let found = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|dir| dir.join("gnome-shell").is_file()))
        .unwrap_or(false);
    if !found {
        bail!("GNOME Shell isn't installed");
    }
    // Without Xwayland, Mutter can't start with X11 support: every other
    // try goes without it.
    let mut args = vec!["--headless", "--wayland"];
    if attempt % 2 == 1 {
        args.push("--no-x11");
    }
    let env = [("XDG_SESSION_TYPE", "wayland"), ("XDG_CURRENT_DESKTOP", "GNOME"), ("XDG_SESSION_DESKTOP", "gnome"), ("GDK_BACKEND", "wayland")];
    if user_manager() {
        let _ = Command::new("systemctl").args(["--user", "reset-failed", SHELL_UNIT]).stderr(Stdio::null()).status();
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--collect", "--quiet", "--unit", SHELL_UNIT, "--description", "GNOME Shell for Glide (no screens)"]);
        for (k, v) in env {
            cmd.arg(format!("--setenv={k}={v}"));
        }
        let status = cmd.arg("gnome-shell").args(&args).status().context("systemd-run")?;
        if status.success() {
            d.st.lock().unwrap().shell = Some(Shell::Unit);
            return Ok(format!("user unit {SHELL_UNIT}, {}", args.join(" ")));
        }
        warn!("desktop: systemd-run failed ({status}); starting the shell here");
    }
    let log = super::paths().logs.join("gnome-shell.log");
    let _ = std::fs::create_dir_all(log.parent().unwrap_or(std::path::Path::new("/")));
    let out = std::fs::File::create(&log).map(Stdio::from).unwrap_or_else(|_| Stdio::null());
    let child = Command::new("gnome-shell").args(&args).envs(env).stdin(Stdio::null()).stdout(Stdio::null()).stderr(out).spawn().context("starting gnome-shell")?;
    d.st.lock().unwrap().shell = Some(Shell::Child(child));
    Ok(format!("{}, log in {}", args.join(" "), log.display()))
}

fn shell_exited(d: &Desktop) -> bool {
    match &mut d.st.lock().unwrap().shell {
        Some(Shell::Child(c)) => !matches!(c.try_wait(), Ok(None)),
        Some(Shell::Unit) => !unit_active(),
        None => true,
    }
}

fn unit_active() -> bool {
    Command::new("systemctl").args(["--user", "is-active", "--quiet", SHELL_UNIT]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Kills a shell that stopped answering, which wouldn't heed SIGTERM.
fn kill_shell(d: &Desktop) {
    match &mut d.st.lock().unwrap().shell {
        Some(Shell::Child(c)) => {
            let _ = c.kill();
        }
        Some(Shell::Unit) => {
            let _ = Command::new("systemctl").args(["--user", "kill", "--signal=SIGKILL", SHELL_UNIT]).stderr(Stdio::null()).status();
        }
        None => {}
    }
}

fn stop_shell(d: &Desktop) {
    let shell = d.st.lock().unwrap().shell.take();
    match shell {
        Some(Shell::Child(mut c)) => {
            unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
            for _ in 0..20 {
                if !matches!(c.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        Some(Shell::Unit) => {
            let _ = Command::new("systemctl").args(["--user", "stop", SHELL_UNIT]).status();
        }
        None => {}
    }
}

/// Keeps the computer awake and the screen unlocked while a session is
/// open: through GNOME's session manager in a desktop session, else logind.
pub struct Awake {
    cookie: Option<(Connection, u32)>,
    _sleep: Option<std::os::fd::OwnedFd>,
}

impl Awake {
    pub fn hold() -> Awake {
        const SUSPEND: u32 = 4;
        const IDLE: u32 = 8;
        let cookie = mutter::session_bus().ok().and_then(|c| {
            let p = mutter::proxy(&c, "org.gnome.SessionManager", "/org/gnome/SessionManager", "org.gnome.SessionManager").ok()?;
            let cookie: u32 = p.call("Inhibit", &("glide", 0u32, "A remote session is open", SUSPEND | IDLE)).ok()?;
            Some((c, cookie))
        });
        let sleep = Connection::system().ok().and_then(|c| {
            let p = mutter::proxy(&c, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager").ok()?;
            let fd: zbus::zvariant::OwnedFd = p.call("Inhibit", &("sleep:idle", "Glide", "A remote session is open", "block")).ok()?;
            Some(std::os::fd::OwnedFd::from(fd))
        });
        Awake { cookie, _sleep: sleep }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some((c, cookie)) = self.cookie.take() {
            if let Ok(p) = mutter::proxy(&c, "org.gnome.SessionManager", "/org/gnome/SessionManager", "org.gnome.SessionManager") {
                let _ = p.call::<_, _, ()>("Uninhibit", &(cookie,));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn os_name_is_never_empty() {
        assert!(!super::os_name().is_empty());
    }
}
