//! GNOME's remote desktop interfaces, served by Mutter on the session bus: a
//! remote desktop session (input and clipboard) with a screen cast session
//! tied to it (one PipeWire stream per screen). Mutter grants both to the
//! signed-in user's own processes without asking. Its display settings
//! (`org.gnome.Mutter.DisplayConfig`) list the screens and set their scale.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};

const RD: &str = "org.gnome.Mutter.RemoteDesktop";
const SC: &str = "org.gnome.Mutter.ScreenCast";
const RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";
const DISPLAY_CONFIG: &str = "org.gnome.Mutter.DisplayConfig";

/// Mutter's cursor modes: the pointer travels as metadata beside the picture.
const CURSOR_METADATA: u32 = 2;

/// How long a call to GNOME may take. A shell that stopped answering must
/// not hold the host: its calls fail, and the desktop supervisor restarts a
/// headless shell of ours that stays that way.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// A new connection to the session bus whose calls give up after `CALL_TIMEOUT`.
pub fn session_bus() -> zbus::Result<Connection> {
    zbus::blocking::connection::Builder::session()?.method_timeout(CALL_TIMEOUT).build()
}

/// A proxy that reads properties when asked (no cache, no extra round trips).
pub fn proxy(conn: &Connection, dest: &'static str, path: &str, iface: &'static str) -> zbus::Result<Proxy<'static>> {
    zbus::blocking::proxy::Builder::<Proxy<'static>>::new(conn)
        .destination(dest)?
        .path(path.to_owned())?
        .interface(iface)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
}

/// Whether Mutter's remote desktop service answers on this bus.
pub fn available(conn: &Connection) -> bool {
    proxy(conn, RD, "/org/gnome/Mutter/RemoteDesktop", RD).and_then(|p| p.get_property::<i32>("Version")).is_ok()
}

/// The clipboard's news from Mutter.
#[derive(Debug)]
pub enum ClipSignal {
    /// Another program (or this session, `ours`) now owns the clipboard.
    OwnerChanged { mime_types: Vec<String>, ours: bool },
    /// A program pastes what this session put on the clipboard.
    Transfer { mime: String, serial: u32 },
}

#[derive(Default)]
struct Shared {
    /// PipeWire node of each stream, by the stream's object path.
    nodes: Mutex<HashMap<String, u32>>,
    nodes_cv: Condvar,
    closed: AtomicBool,
    clip: Mutex<Option<Box<dyn Fn(ClipSignal) + Send>>>,
    /// Our two sessions' object paths: every client's signals come by.
    ours: Mutex<Vec<String>>,
}

/// A remote desktop session with its screen cast session.
pub struct Session {
    conn: Connection,
    rd: Proxy<'static>,
    sc: Option<Proxy<'static>>,
    shared: Arc<Shared>,
    stop_pump: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    started: AtomicBool,
}

/// One screen being recorded: the stream's object path (input on that
/// screen is addressed by it) and its PipeWire node once Mutter made it.
pub struct Recording {
    pub path: String,
    proxy: Proxy<'static>,
}

impl Session {
    /// A new session on its own connection to the session bus: Mutter lets
    /// only the connection that made a session use it. `screens` adds a
    /// screen cast session for recording screens (not needed for the clipboard).
    pub fn new(screens: bool) -> Result<Session> {
        let conn = session_bus().context("connecting to the session bus")?;
        let conn = &conn;
        let shared = Arc::new(Shared::default());
        // Listen before anything starts: the streams' nodes are announced once.
        let (stop_pump, ready) = spawn_pump(conn, shared.clone())?;
        ready.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("D-Bus signal listener didn't start"))??;
        let rdm = proxy(conn, RD, "/org/gnome/Mutter/RemoteDesktop", RD)?;
        let path: OwnedObjectPath = rdm.call("CreateSession", &()).map_err(|e| anyhow!("{}", dbus_message(&e)))?;
        let rd = proxy(conn, RD, path.as_str(), RD_SESSION)?;
        shared.ours.lock().unwrap().push(path.as_str().to_owned());
        let sc = if screens {
            let id: String = rd.get_property("SessionId")?;
            let scm = proxy(conn, SC, "/org/gnome/Mutter/ScreenCast", SC)?;
            let mut opts: HashMap<&str, Value> = HashMap::new();
            opts.insert("remote-desktop-session-id", Value::from(id.as_str()));
            // Animations cost frames and bandwidth and add latency; Mutter
            // brings them back when the session ends.
            opts.insert("disable-animations", Value::from(true));
            let sc_path: OwnedObjectPath = scm.call("CreateSession", &(opts,)).context("creating a screen cast session")?;
            shared.ours.lock().unwrap().push(sc_path.as_str().to_owned());
            Some(proxy(conn, SC, sc_path.as_str(), SC_SESSION)?)
        } else {
            None
        };
        Ok(Session { conn: conn.clone(), rd, sc, shared, stop_pump: Mutex::new(Some(stop_pump)), started: AtomicBool::new(false) })
    }

    /// The session's own connection to the bus.
    pub fn bus(&self) -> &Connection {
        &self.conn
    }

    fn screens(&self) -> Result<&Proxy<'static>> {
        self.sc.as_ref().ok_or_else(|| anyhow!("a session without screens"))
    }

    /// Records monitor `connector` ("" for the primary one).
    pub fn record_monitor(&self, connector: &str) -> Result<Recording> {
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("cursor-mode", Value::from(CURSOR_METADATA));
        let path: OwnedObjectPath = self.screens()?.call("RecordMonitor", &(connector, props)).map_err(|e| anyhow!("{}", dbus_message(&e)))?;
        self.recording(path)
    }

    /// Records a new virtual monitor, made at the size the stream negotiates.
    /// `platform` makes it a monitor like a real one (panel, windows), for a
    /// session without screens.
    pub fn record_virtual(&self, platform: bool) -> Result<Recording> {
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("cursor-mode", Value::from(CURSOR_METADATA));
        props.insert("is-platform", Value::from(platform));
        let path: OwnedObjectPath = self.screens()?.call("RecordVirtual", &(props,)).map_err(|e| anyhow!("{}", dbus_message(&e)))?;
        self.recording(path)
    }

    fn recording(&self, path: OwnedObjectPath) -> Result<Recording> {
        let proxy = proxy(&self.conn, SC, path.as_str(), SC_STREAM)?;
        Ok(Recording { path: path.as_str().to_owned(), proxy })
    }

    /// Starts the session (and its streams) the first time; streams added
    /// later start on their own.
    pub fn start(&self, rec: &Recording) -> Result<()> {
        if self.started.load(Ordering::Relaxed) {
            rec.proxy.call::<_, _, ()>("Start", &()).context("starting a screen cast stream")?;
        } else {
            self.rd.call::<_, _, ()>("Start", &()).map_err(|e| anyhow!("{}", dbus_message(&e)))?;
            self.started.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Waits for the PipeWire node of a started stream.
    pub fn node(&self, rec: &Recording, timeout: Duration) -> Result<u32> {
        let deadline = Instant::now() + timeout;
        let mut nodes = self.shared.nodes.lock().unwrap();
        loop {
            if let Some(n) = nodes.get(&rec.path) {
                return Ok(*n);
            }
            if self.closed() {
                bail!("the remote desktop session closed");
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("Mutter didn't start the stream");
            }
            nodes = self.shared.nodes_cv.wait_timeout(nodes, left).unwrap().0;
        }
    }

    /// Stops recording one screen (an extra display going away).
    pub fn stop_recording(&self, rec: &Recording) {
        let _ = rec.proxy.call_noreply("Stop", &());
        self.shared.nodes.lock().unwrap().remove(&rec.path);
    }

    /// Mutter closed the session (the screen locked, the shell restarted).
    pub fn closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    // ---- input (no replies awaited: Mutter handles calls in order) ----

    pub fn pointer_to(&self, stream: &str, x: f64, y: f64) {
        let _ = self.rd.call_noreply("NotifyPointerMotionAbsolute", &(stream, x, y));
    }

    /// `button` is an evdev code (BTN_LEFT…).
    pub fn button(&self, button: i32, down: bool) {
        let _ = self.rd.call_noreply("NotifyPointerButton", &(button, down));
    }

    /// Smooth scrolling; 10.0 is one wheel step.
    pub fn scroll(&self, dx: f64, dy: f64, flags: u32) {
        let _ = self.rd.call_noreply("NotifyPointerAxis", &(dx, dy, flags));
    }

    /// Whole wheel steps on `axis` (0 vertical, 1 horizontal); positive is down or right.
    pub fn scroll_steps(&self, axis: u32, steps: i32) {
        let _ = self.rd.call_noreply("NotifyPointerAxisDiscrete", &(axis, steps));
    }

    pub fn key(&self, evdev: u32, down: bool) {
        let _ = self.rd.call_noreply("NotifyKeyboardKeycode", &(evdev, down));
    }

    pub fn keysym(&self, keysym: u32, down: bool) {
        let _ = self.rd.call_noreply("NotifyKeyboardKeysym", &(keysym, down));
    }

    /// Caps Lock and Num Lock as the PC has them (GNOME 46 and later).
    pub fn lock_keys(&self) -> Option<(bool, bool)> {
        let caps = self.rd.get_property::<bool>("CapsLockState").ok()?;
        let num = self.rd.get_property::<bool>("NumLockState").ok()?;
        Some((caps, num))
    }

    // ---- clipboard ----

    /// Starts following the clipboard; `news` hears about it (on the
    /// thread that follows Mutter's signals, so it mustn't wait).
    pub fn enable_clipboard(&self, news: impl Fn(ClipSignal) + Send + 'static) -> Result<()> {
        *self.shared.clip.lock().unwrap() = Some(Box::new(news));
        let opts: HashMap<&str, Value> = HashMap::new();
        self.rd.call::<_, _, ()>("EnableClipboard", &(opts,)).context("enabling the clipboard")
    }

    /// Offers `mime_types` as this session's clipboard.
    pub fn set_selection(&self, mime_types: &[&str]) -> Result<()> {
        let mut opts: HashMap<&str, Value> = HashMap::new();
        opts.insert("mime-types", Value::from(mime_types.to_vec()));
        self.rd.call::<_, _, ()>("SetSelection", &(opts,)).context("setting the clipboard")
    }

    /// Where to write what a program pastes (after a `Transfer`).
    pub fn selection_write(&self, serial: u32) -> Result<std::os::fd::OwnedFd> {
        let fd: OwnedFd = self.rd.call("SelectionWrite", &(serial,))?;
        Ok(fd.into())
    }

    pub fn selection_write_done(&self, serial: u32, ok: bool) {
        let _ = self.rd.call_noreply("SelectionWriteDone", &(serial, ok));
    }

    /// Where to read the clipboard as `mime`.
    pub fn selection_read(&self, mime: &str) -> Result<std::os::fd::OwnedFd> {
        let fd: OwnedFd = self.rd.call("SelectionRead", &(mime,)).map_err(|e| anyhow!("{}", dbus_message(&e)))?;
        Ok(fd.into())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.started.load(Ordering::Relaxed) && !self.closed() {
            // Waits for the answer, so the session is gone before a new one starts.
            let _ = self.rd.call::<_, _, ()>("Stop", &());
        }
        if let Some(stop) = self.stop_pump.lock().unwrap().take() {
            let _ = stop.send(());
        }
    }
}

/// A list of strings: Mutter announces the clipboard's types as `(as)`,
/// though it takes them as `as`.
fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Structure(s) => s.fields().first().map(strings).unwrap_or_default(),
        Value::Value(inner) => strings(inner),
        Value::Array(a) => a
            .iter()
            .filter_map(|x| match x {
                Value::Str(s) => Some(s.as_str().to_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The text of a D-Bus error, without the error's name.
pub fn dbus_message(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(_, Some(msg), _) => msg.clone(),
        other => other.to_string(),
    }
}

type Ready = std::sync::mpsc::Receiver<Result<()>>;

/// Follows Mutter's signals on its own thread until told to stop: streams'
/// nodes, the session closing, and the clipboard.
fn spawn_pump(conn: &Connection, shared: Arc<Shared>) -> Result<(tokio::sync::oneshot::Sender<()>, Ready)> {
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let conn = conn.inner().clone();
    std::thread::Builder::new().name("mutter-signals".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready_tx.send(Err(e.into()));
                return;
            }
        };
        rt.block_on(async move {
            let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).path_namespace("/org/gnome/Mutter").map(|b| b.build());
            let stream = match rule {
                Ok(rule) => zbus::MessageStream::for_match_rule(rule, &conn, None).await,
                Err(e) => Err(e),
            };
            let mut stream = match stream {
                Ok(s) => {
                    let _ = ready_tx.send(Ok(()));
                    s
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.into()));
                    return;
                }
            };
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    m = stream.next() => match m {
                        Some(Ok(m)) => dispatch(&shared, &m),
                        Some(Err(_)) => continue,
                        None => {
                            shared.closed.store(true, Ordering::Relaxed);
                            break;
                        }
                    },
                }
            }
        });
    })?;
    Ok((stop_tx, ready_rx))
}

fn dispatch(shared: &Shared, m: &zbus::Message) {
    let h = m.header();
    let (Some(member), Some(path)) = (h.member(), h.path()) else { return };
    let iface = h.interface().map(|i| i.as_str().to_owned()).unwrap_or_default();
    let ours = || shared.ours.lock().unwrap().iter().any(|p| p == path.as_str());
    match (iface.as_str(), member.as_str()) {
        (SC_STREAM, "PipeWireStreamAdded") => {
            if let Ok(node) = m.body().deserialize::<u32>() {
                debug!("stream {} is PipeWire node {node}", path.as_str());
                shared.nodes.lock().unwrap().insert(path.as_str().to_owned(), node);
                shared.nodes_cv.notify_all();
            }
        }
        (RD_SESSION, "Closed") | (SC_SESSION, "Closed") if ours() => {
            shared.closed.store(true, Ordering::Relaxed);
            shared.nodes_cv.notify_all();
        }
        (RD_SESSION, "SelectionOwnerChanged") if ours() => {
            let Ok(opts) = m.body().deserialize::<HashMap<String, OwnedValue>>() else { return };
            let mime_types = opts.get("mime-types").map(|v| strings(v)).unwrap_or_default();
            let ours = opts.get("session-is-owner").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
            if let Some(news) = shared.clip.lock().unwrap().as_ref() {
                news(ClipSignal::OwnerChanged { mime_types, ours });
            }
        }
        (RD_SESSION, "SelectionTransfer") if ours() => {
            let Ok((mime, serial)) = m.body().deserialize::<(String, u32)>() else { return };
            if let Some(news) = shared.clip.lock().unwrap().as_ref() {
                news(ClipSignal::Transfer { mime, serial });
            }
        }
        _ => {}
    }
}

/// A screen as GNOME's display settings describe it.
#[derive(Clone, Debug)]
pub struct Monitor {
    pub connector: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
    pub scale: f64,
    pub primary: bool,
    /// The current mode's id, for changing its scale.
    pub mode_id: String,
    /// Sizes at the current refresh rate.
    pub modes: Vec<(u32, u32)>,
}

type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type PhysicalMonitor = (MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, OwnedValue>);
type CurrentState = (u32, Vec<PhysicalMonitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>);

fn flag(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
    props.get(key).and_then(|v| bool::try_from(v).ok()).unwrap_or(false)
}

/// The screens in use, the primary one first, and the settings' serial.
pub fn monitors(conn: &Connection) -> Result<(u32, Vec<Monitor>)> {
    let p = proxy(conn, DISPLAY_CONFIG, "/org/gnome/Mutter/DisplayConfig", DISPLAY_CONFIG)?;
    let (serial, physical, logical, _): CurrentState = p.call("GetCurrentState", &())?;
    let mut out = Vec::new();
    for (x, y, scale, _transform, primary, specs, _) in logical {
        for spec in specs {
            let Some((_, modes, props)) = physical.iter().find(|m| m.0.0 == spec.0) else { continue };
            let Some(cur) = modes.iter().find(|m| flag(&m.6, "is-current")) else { continue };
            let name = props.get("display-name").and_then(|v| v.try_clone().ok()).and_then(|v| String::try_from(v).ok()).unwrap_or_else(|| spec.0.clone());
            let mut sizes: Vec<(u32, u32)> =
                modes.iter().filter(|m| (m.3 - cur.3).abs() < 0.5).map(|m| (m.1.max(0) as u32, m.2.max(0) as u32)).collect();
            sizes.dedup();
            out.push(Monitor {
                connector: spec.0.clone(),
                name,
                x,
                y,
                width: cur.1.max(0) as u32,
                height: cur.2.max(0) as u32,
                refresh: cur.3,
                scale,
                primary,
                mode_id: cur.0.clone(),
                modes: sizes,
            });
        }
    }
    out.sort_by_key(|m| (!m.primary, m.x, m.y));
    Ok((serial, out))
}

/// Lays the screens out again: each `(monitor, x, y, scale)`, the first one
/// primary. Temporary: GNOME doesn't keep it for the next sign-in.
pub fn arrange(conn: &Connection, serial: u32, layout: &[(&Monitor, i32, i32, f64)]) -> Result<()> {
    let p = proxy(conn, DISPLAY_CONFIG, "/org/gnome/Mutter/DisplayConfig", DISPLAY_CONFIG)?;
    type Assigned<'a> = (&'a str, &'a str, HashMap<&'a str, Value<'a>>);
    let logical: Vec<(i32, i32, f64, u32, bool, Vec<Assigned>)> = layout
        .iter()
        .enumerate()
        .map(|(i, (m, x, y, scale))| (*x, *y, *scale, 0u32, i == 0, vec![(m.connector.as_str(), m.mode_id.as_str(), HashMap::new())]))
        .collect();
    let props: HashMap<&str, Value> = HashMap::new();
    const TEMPORARY: u32 = 1;
    p.call::<_, _, ()>("ApplyMonitorsConfig", &(serial, TEMPORARY, logical, props)).map_err(|e| {
        warn!("display settings: {}", dbus_message(&e));
        anyhow!("{}", dbus_message(&e))
    })
}

/// The supported scales of `connector`'s current mode.
pub fn scales(conn: &Connection, connector: &str) -> Vec<f64> {
    let Ok(p) = proxy(conn, DISPLAY_CONFIG, "/org/gnome/Mutter/DisplayConfig", DISPLAY_CONFIG) else { return Vec::new() };
    let Ok((_, physical, _, _)) = p.call::<_, _, CurrentState>("GetCurrentState", &()) else { return Vec::new() };
    physical
        .iter()
        .find(|m| m.0.0 == connector)
        .and_then(|m| m.1.iter().find(|mode| flag(&mode.6, "is-current")))
        .map(|mode| mode.5.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{StructureBuilder, Value};

    #[test]
    fn mime_types_as_mutter_sends_them() {
        let list = vec!["text/plain;charset=utf-8".to_string(), "UTF8_STRING".to_string()];
        let wrapped = Value::Structure(StructureBuilder::new().add_field(list.clone()).build().unwrap());
        assert_eq!(strings(&wrapped), list);
        assert_eq!(strings(&Value::from(list.clone())), list);
        assert!(strings(&Value::from(3u32)).is_empty());
    }
}
