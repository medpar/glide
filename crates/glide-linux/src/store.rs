//! What Glide keeps on this computer, in `~/.config/glide` (XDG_CONFIG_HOME):
//!
//! - `pcs.json`: the saved PCs, readable only by the user (0600). Its keys
//!   and values are the Mac app's (`mac/Glide/Core/Models.swift`), and every
//!   key is read with a fallback, so a file any version wrote always loads.
//! - `settings.json`: this app's preferences.
//! - `identity`: this computer's long-term key (0600).
//! - `secrets/unlock-<PC>`: the Windows sign-in typed on a locked PC (0600).
//!
//! The sharing service keeps its own `host.json` in the same folder.

use glide_core::crypto::{Identity, b64};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("glide")
}

pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("glide")
}

/// Writes `data` to `path` in one step (a reader never sees half a file),
/// readable only by the user, in a folder only the user can open.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

// MARK: - Dates as the Mac writes them ("2026-12-16T21:08:02Z")

pub fn now_unix() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// "just now", "5 minutes ago", "yesterday", "3 weeks ago"…
pub fn relative_time(t: i64, now: i64) -> String {
    let s = (now - t).max(0);
    let plural = |n: i64, unit: &str| if n == 1 { format!("1 {unit} ago") } else { format!("{n} {unit}s ago") };
    match s {
        0..60 => "just now".into(),
        60..3_600 => plural(s / 60, "minute"),
        3_600..86_400 => plural(s / 3_600, "hour"),
        86_400..172_800 => "yesterday".into(),
        172_800..604_800 => plural(s / 86_400, "day"),
        604_800..1_209_600 => "last week".into(),
        1_209_600..2_592_000 => plural(s / 604_800, "week"),
        2_592_000..5_184_000 => "last month".into(),
        5_184_000..31_536_000 => plural(s / 2_592_000, "month"),
        31_536_000..63_072_000 => "last year".into(),
        _ => plural(s / 31_536_000, "year"),
    }
}

fn days_to_civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn civil_to_days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn iso8601(t: i64) -> String {
    let (y, m, d) = days_to_civil(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Reads "YYYY-MM-DDTHH:MM:SS" with an optional fraction and "Z" or "+HH:MM".
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let s = s.trim();
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut t = civil_to_days(y, mo as u32, d as u32) * 86_400 + h * 3600 + mi * 60 + se;
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    if let Some(off) = rest.strip_prefix('+').map(|o| (1, o)).or_else(|| rest.strip_prefix('-').map(|o| (-1, o))) {
        let (sign, o) = off;
        let oh = o.get(0..2)?.parse::<i64>().ok()?;
        let om = o.get(3..5).and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
        t -= sign * (oh * 3600 + om * 60);
    }
    Some(t)
}

// MARK: - IDs

/// "123456789" → "123 456 789".
pub fn format_id(id: &str) -> String {
    let d: String = id.chars().filter(char::is_ascii_digit).collect();
    if d.len() != 9 {
        return d;
    }
    format!("{} {} {}", &d[0..3], &d[3..6], &d[6..9])
}

pub fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

pub fn is_valid_id(s: &str) -> bool {
    let d = digits(s);
    d.len() == 9 && !d.starts_with('0')
}

pub fn new_uuid() -> String {
    let mut b = [0u8; 16];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        b.copy_from_slice(&t.to_le_bytes());
    }
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

// MARK: - The saved PC

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Resolution {
    /// The PC's desktop follows the window ("matchMac").
    #[default]
    FitWindow,
    /// The PC keeps its own resolution ("keep").
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ClipboardMode {
    #[default]
    Bidirectional,
    LocalToRemote,
    RemoteToLocal,
    Disabled,
}

impl ClipboardMode {
    pub const ALL: [ClipboardMode; 4] =
        [ClipboardMode::Bidirectional, ClipboardMode::LocalToRemote, ClipboardMode::RemoteToLocal, ClipboardMode::Disabled];

    pub fn title(self) -> &'static str {
        match self {
            ClipboardMode::Bidirectional => "Bidirectional",
            ClipboardMode::LocalToRemote => "Local to Remote Only",
            ClipboardMode::RemoteToLocal => "Remote to Local Only",
            ClipboardMode::Disabled => "Disabled",
        }
    }

    fn key(self) -> &'static str {
        match self {
            ClipboardMode::Bidirectional => "bidirectional",
            ClipboardMode::LocalToRemote => "macToPC",
            ClipboardMode::RemoteToLocal => "pcToMac",
            ClipboardMode::Disabled => "off",
        }
    }

    pub fn wire(self) -> glide_core::ClipboardMode {
        match self {
            ClipboardMode::Bidirectional => glide_core::ClipboardMode::Bidirectional,
            ClipboardMode::LocalToRemote => glide_core::ClipboardMode::LocalToRemote,
            ClipboardMode::RemoteToLocal => glide_core::ClipboardMode::RemoteToLocal,
            ClipboardMode::Disabled => glide_core::ClipboardMode::Disabled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Sound {
    /// Play the PC's sound here ("onThisMac").
    #[default]
    Here,
    /// Leave it on the PC ("onPC").
    Remote,
}

impl Sound {
    pub const ALL: [Sound; 2] = [Sound::Here, Sound::Remote];

    pub fn title(self) -> &'static str {
        match self {
            Sound::Here => "On this computer",
            Sound::Remote => "On the remote PC",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Sound::Here => "onThisMac",
            Sound::Remote => "onPC",
        }
    }

    pub fn wire(self) -> glide_core::SoundMode {
        match self {
            Sound::Here => glide_core::SoundMode::OnThisMac,
            Sound::Remote => glide_core::SoundMode::OnRemote,
        }
    }
}

/// A network adapter that can wake the PC ("AA:BB:CC:DD:EE:FF", "192.168.1.20/24").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeAdapter {
    pub mac: String,
    pub ipv4: Option<String>,
    pub wired: bool,
    pub armed: bool,
}

impl WakeAdapter {
    pub fn from_wire(a: &glide_core::WakeAdapter) -> WakeAdapter {
        WakeAdapter {
            mac: a.mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"),
            ipv4: a.ipv4.map(|(ip, prefix)| format!("{}.{}.{}.{}/{prefix}", ip[0], ip[1], ip[2], ip[3])),
            wired: a.wired,
            armed: a.armed,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pc {
    pub id: String,
    /// The 9-digit ID, digits only.
    pub host_id: String,
    /// Chosen here; empty means the PC's own name.
    pub friendly_name: String,
    /// The name the PC reported last time.
    pub host_name: String,
    pub favorite: bool,
    /// The PC's key, pinned on the first connection (base64).
    pub pinned_key: Option<String>,
    pub last_connected: Option<i64>,
    pub start_full_screen: bool,
    pub resolution: Resolution,
    pub clipboard: ClipboardMode,
    pub sound: Sound,
    pub reconnect: bool,
    pub swap_mouse_buttons: bool,
    /// The PC's display shown last time.
    pub display: Option<u32>,
    pub wake: Vec<WakeAdapter>,
    /// Keys this version doesn't use (the Mac's folders, cameras…), kept as they were.
    pub other: Map<String, Value>,
}

const PC_KEYS: [&str; 16] = [
    "id",
    "hostID",
    "friendlyName",
    "hostName",
    "favorite",
    "pinnedKey",
    "lastConnected",
    "startFullScreen",
    "resolution",
    "clipboard",
    "sound",
    "reconnect",
    "swapMouseButtons",
    "display",
    "wake",
    "settingsVersion",
];

impl Pc {
    pub fn new(host_id: &str) -> Pc {
        Pc {
            id: new_uuid(),
            host_id: digits(host_id),
            friendly_name: String::new(),
            host_name: String::new(),
            favorite: false,
            pinned_key: None,
            last_connected: None,
            start_full_screen: false,
            resolution: Resolution::FitWindow,
            clipboard: ClipboardMode::Bidirectional,
            sound: Sound::Here,
            reconnect: true,
            swap_mouse_buttons: false,
            display: None,
            wake: Vec::new(),
            other: Map::new(),
        }
    }

    pub fn display_name(&self) -> String {
        if !self.friendly_name.trim().is_empty() {
            self.friendly_name.trim().to_string()
        } else if !self.host_name.is_empty() {
            self.host_name.clone()
        } else {
            format_id(&self.host_id)
        }
    }

    /// Any missing or odd value takes its default; only the ID is required.
    pub fn from_json(v: &Value) -> Option<Pc> {
        let o = v.as_object()?;
        let host_id = digits(o.get("hostID")?.as_str()?);
        if host_id.is_empty() {
            return None;
        }
        let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
        let b = |k: &str, d: bool| o.get(k).and_then(Value::as_bool).unwrap_or(d);
        let version = o.get("settingsVersion").and_then(Value::as_i64).unwrap_or(0);
        let mut pc = Pc::new(&host_id);
        pc.id = s("id").filter(|i| !i.is_empty()).unwrap_or_else(new_uuid);
        pc.friendly_name = s("friendlyName").unwrap_or_default();
        pc.host_name = s("hostName").unwrap_or_default();
        pc.favorite = b("favorite", false);
        pc.pinned_key = s("pinnedKey").filter(|k| !k.is_empty());
        pc.last_connected = s("lastConnected").and_then(|d| parse_iso8601(&d));
        pc.start_full_screen = b("startFullScreen", false);
        // Before version 1 "keep" was only the default, never a choice.
        pc.resolution =
            if version >= 1 && s("resolution").as_deref() == Some("keep") { Resolution::Keep } else { Resolution::FitWindow };
        pc.clipboard = match s("clipboard").as_deref() {
            Some("macToPC") => ClipboardMode::LocalToRemote,
            Some("pcToMac") => ClipboardMode::RemoteToLocal,
            Some("off") => ClipboardMode::Disabled,
            _ => ClipboardMode::Bidirectional,
        };
        pc.sound = match s("sound").as_deref() {
            Some("onThisMac") | None => Sound::Here,
            Some(_) => Sound::Remote,
        };
        pc.reconnect = b("reconnect", true);
        pc.swap_mouse_buttons = b("swapMouseButtons", false);
        pc.display = o.get("display").and_then(Value::as_u64).and_then(|d| u32::try_from(d).ok());
        pc.wake = o
            .get("wake")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|w| {
                        Some(WakeAdapter {
                            mac: w.get("mac")?.as_str()?.to_string(),
                            ipv4: w.get("ipv4").and_then(Value::as_str).map(str::to_string),
                            wired: w.get("wired").and_then(Value::as_bool).unwrap_or(false),
                            armed: w.get("armed").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        pc.other = o.iter().filter(|(k, _)| !PC_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        Some(pc)
    }

    pub fn to_json(&self) -> Value {
        let mut o = self.other.clone();
        let mut put = |k: &str, v: Value| {
            o.insert(k.to_string(), v);
        };
        put("id", json!(self.id));
        put("hostID", json!(self.host_id));
        put("friendlyName", json!(self.friendly_name));
        put("hostName", json!(self.host_name));
        put("favorite", json!(self.favorite));
        put("startFullScreen", json!(self.start_full_screen));
        put("resolution", json!(if self.resolution == Resolution::Keep { "keep" } else { "matchMac" }));
        put("clipboard", json!(self.clipboard.key()));
        put("sound", json!(self.sound.key()));
        put("reconnect", json!(self.reconnect));
        put("swapMouseButtons", json!(self.swap_mouse_buttons));
        put(
            "wake",
            Value::Array(
                self.wake
                    .iter()
                    .map(|w| {
                        let mut a = json!({"mac": w.mac, "wired": w.wired, "armed": w.armed});
                        if let Some(ip) = &w.ipv4 {
                            a["ipv4"] = json!(ip);
                        }
                        a
                    })
                    .collect(),
            ),
        );
        put("settingsVersion", json!(1));
        if let Some(k) = &self.pinned_key {
            put("pinnedKey", json!(k));
        }
        if let Some(t) = self.last_connected {
            put("lastConnected", json!(iso8601(t)));
        }
        if let Some(d) = self.display {
            put("display", json!(d));
        }
        Value::Object(o)
    }
}

// MARK: - Settings

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// How this computer appears on the PCs; empty means its own name.
    pub device_name: String,
    pub show_thumbnails: bool,
    pub auto_update: bool,
    pub prefer_hevc: bool,
    /// 0 = automatic.
    pub max_bitrate_kbps: u32,
    pub allow_direct: bool,
    /// Empty means the relay Glide was built for.
    pub relay: String,
    other: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device_name: String::new(),
            show_thumbnails: true,
            auto_update: true,
            prefer_hevc: true,
            max_bitrate_kbps: 0,
            allow_direct: true,
            relay: String::new(),
            other: Map::new(),
        }
    }
}

impl Settings {
    fn from_json(v: &Value) -> Settings {
        let d = Settings::default();
        let Some(o) = v.as_object() else { return d };
        let b = |k: &str, d: bool| o.get(k).and_then(Value::as_bool).unwrap_or(d);
        let s = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Settings {
            device_name: s("deviceName"),
            show_thumbnails: b("showThumbnails", d.show_thumbnails),
            auto_update: b("autoUpdate", d.auto_update),
            prefer_hevc: b("preferHEVC", d.prefer_hevc),
            max_bitrate_kbps: o.get("maxBitrateKbps").and_then(Value::as_u64).map(|v| v.min(1_000_000) as u32).unwrap_or(0),
            allow_direct: b("allowDirect", d.allow_direct),
            relay: s("relay"),
            other: o.clone(),
        }
    }

    fn to_json(&self) -> Value {
        let mut o = self.other.clone();
        o.insert("deviceName".into(), json!(self.device_name));
        o.insert("showThumbnails".into(), json!(self.show_thumbnails));
        o.insert("autoUpdate".into(), json!(self.auto_update));
        o.insert("preferHEVC".into(), json!(self.prefer_hevc));
        o.insert("maxBitrateKbps".into(), json!(self.max_bitrate_kbps));
        o.insert("allowDirect".into(), json!(self.allow_direct));
        o.insert("relay".into(), json!(self.relay));
        Value::Object(o)
    }

    pub fn device_name_or_default(&self) -> String {
        let n = self.device_name.trim();
        if n.is_empty() { computer_name() } else { n.to_string() }
    }

    pub fn relay_or_default(&self) -> String {
        if let Ok(r) = std::env::var("GLIDE_RELAY") {
            if !r.trim().is_empty() {
                return r.trim().trim_end_matches('/').to_string();
            }
        }
        let r = self.relay.trim();
        if r.is_empty() { glide_core::default_relay() } else { r.trim_end_matches('/').to_string() }
    }
}

/// This computer's name as GNOME shows it (Settings › System › About).
pub fn computer_name() -> String {
    if let Ok(info) = std::fs::read_to_string("/etc/machine-info") {
        if let Some(name) = shell_var(&info, "PRETTY_HOSTNAME").filter(|n| !n.is_empty()) {
            return name;
        }
    }
    let host = gtk::glib::host_name().to_string();
    if host.is_empty() { "Linux".into() } else { host }
}

/// The distribution's name ("Ubuntu 24.04.1 LTS"), as `Hello.os` carries it.
pub fn os_name() -> String {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(n) = shell_var(&text, "PRETTY_NAME").filter(|n| !n.is_empty()) {
                return n;
            }
        }
    }
    "Linux".into()
}

/// A `KEY=value` line of an os-release style file, unquoted.
fn shell_var(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix(key)?.strip_prefix('=')?;
        Some(v.trim().trim_matches('"').trim_matches('\'').to_string())
    })
}

// MARK: - The store

pub struct Store {
    pub pcs: Vec<Pc>,
    pub settings: Settings,
    dir: PathBuf,
    /// Test runs keep nothing on disk.
    ephemeral: bool,
}

impl Store {
    pub fn load() -> Store {
        let dir = config_dir();
        let mut pcs = Vec::new();
        let file = dir.join("pcs.json");
        match std::fs::read(&file) {
            Ok(data) => match serde_json::from_slice::<Value>(&data) {
                Ok(Value::Array(items)) => pcs = items.iter().filter_map(Pc::from_json).collect(),
                _ => {
                    // Keep what can't be read instead of overwriting it.
                    let _ = std::fs::rename(&file, dir.join("pcs.unreadable.json"));
                }
            },
            Err(_) => {}
        }
        let settings = std::fs::read(dir.join("settings.json"))
            .ok()
            .and_then(|d| serde_json::from_slice::<Value>(&d).ok())
            .map(|v| Settings::from_json(&v))
            .unwrap_or_default();
        Store { pcs, settings, dir, ephemeral: false }
    }

    /// For test runs: nothing is read or written.
    pub fn ephemeral(pcs: Vec<Pc>) -> Store {
        Store { pcs, settings: Settings::default(), dir: config_dir(), ephemeral: true }
    }

    pub fn save_pcs(&self) {
        if self.ephemeral {
            return;
        }
        let list = Value::Array(self.pcs.iter().map(Pc::to_json).collect());
        let mut data = serde_json::to_vec_pretty(&list).unwrap_or_default();
        data.push(b'\n');
        if let Err(e) = write_private(&self.dir.join("pcs.json"), &data) {
            eprintln!("glide: couldn't save the PCs: {e}");
        }
    }

    pub fn save_settings(&self) {
        if self.ephemeral {
            return;
        }
        let mut data = serde_json::to_vec_pretty(&self.settings.to_json()).unwrap_or_default();
        data.push(b'\n');
        if let Err(e) = write_private(&self.dir.join("settings.json"), &data) {
            eprintln!("glide: couldn't save the settings: {e}");
        }
    }

    pub fn pc(&self, id: &str) -> Option<&Pc> {
        self.pcs.iter().find(|p| p.id == id)
    }

    pub fn update(&mut self, id: &str, f: impl FnOnce(&mut Pc)) {
        if let Some(p) = self.pcs.iter_mut().find(|p| p.id == id) {
            f(p);
            self.save_pcs();
        }
    }

    pub fn add(&mut self, pc: Pc) {
        self.pcs.push(pc);
        self.save_pcs();
    }

    pub fn remove(&mut self, id: &str) {
        self.pcs.retain(|p| p.id != id);
        self.save_pcs();
        set_unlock_secret(id, None);
        let _ = std::fs::remove_file(thumbnail_path(id));
    }

    pub fn find_by_host(&self, host_id: &str) -> Option<&Pc> {
        let d = digits(host_id);
        self.pcs.iter().find(|p| p.host_id == d)
    }
}

// MARK: - Identity and secrets

static IDENTITY_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Test runs use an identity of their own.
pub fn set_identity_override(id: String) {
    let _ = IDENTITY_OVERRIDE.set(id);
}

/// This computer's long-term identity (base64), created on first use.
pub fn identity() -> String {
    if let Some(id) = IDENTITY_OVERRIDE.get() {
        return id.clone();
    }
    let path = config_dir().join("identity");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim();
        if glide_core::crypto::unb64(s).ok().and_then(|b| Identity::from_bytes(&b).ok()).is_some() {
            return s.to_string();
        }
    }
    let id = b64(&Identity::generate().to_bytes());
    if let Err(e) = write_private(&path, format!("{id}\n").as_bytes()) {
        eprintln!("glide: couldn't save this computer's identity: {e}");
    }
    id
}

fn secret_path(pc: &str) -> PathBuf {
    let safe: String = pc.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    config_dir().join("secrets").join(format!("unlock-{safe}"))
}

/// The Windows sign-in saved for a PC.
pub fn unlock_secret(pc: &str) -> Option<String> {
    std::fs::read_to_string(secret_path(pc)).ok().filter(|s| !s.is_empty())
}

pub fn set_unlock_secret(pc: &str, secret: Option<&str>) {
    let path = secret_path(pc);
    match secret.filter(|s| !s.is_empty()) {
        Some(s) => {
            if let Err(e) = write_private(&path, s.as_bytes()) {
                eprintln!("glide: couldn't save the Windows sign-in: {e}");
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn thumbnail_path(pc: &str) -> PathBuf {
    let safe: String = pc.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    cache_dir().join("thumbnails").join(format!("{safe}.png"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        let t = 1_797_455_282;
        assert_eq!(parse_iso8601(&iso8601(t)), Some(t));
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(parse_iso8601("2026-12-16T21:08:02Z"), Some(1_797_455_282));
        assert_eq!(parse_iso8601("2026-12-16T22:08:02.123+01:00"), Some(1_797_455_282));
    }

    #[test]
    fn reads_what_the_mac_writes() {
        let v: Value = serde_json::from_str(
            r#"{"id":"5A1F0C2E-0000-4000-8000-000000000001","hostID":"482915730","friendlyName":"Work laptop",
            "favorite":true,"resolution":"keep","settingsVersion":1,"clipboard":"pcToMac","sound":"onPC",
            "redirectCameras":false,"folders":[],"lastConnected":"2026-12-16T21:08:02Z"}"#,
        )
        .unwrap();
        let pc = Pc::from_json(&v).unwrap();
        assert_eq!(pc.display_name(), "Work laptop");
        assert_eq!(pc.resolution, Resolution::Keep);
        assert_eq!(pc.clipboard, ClipboardMode::RemoteToLocal);
        assert_eq!(pc.sound, Sound::Remote);
        assert!(pc.reconnect);
        let back = pc.to_json();
        assert_eq!(back["redirectCameras"], json!(false));
        assert_eq!(back["lastConnected"], json!("2026-12-16T21:08:02Z"));
        assert_eq!(Pc::from_json(&back).unwrap(), pc);
        // Odd values fall back to defaults; only the ID is required.
        let odd = Pc::from_json(&json!({"hostID": "905 112 874", "favorite": "yes", "display": -1})).unwrap();
        assert_eq!(odd.host_id, "905112874");
        assert!(!odd.favorite);
        assert_eq!(odd.display, None);
        assert_eq!(odd.display_name(), "905 112 874");
        assert!(Pc::from_json(&json!({"friendlyName": "x"})).is_none());
    }

    #[test]
    fn ids() {
        assert!(is_valid_id("482 915 730"));
        assert!(!is_valid_id("082915730"));
        assert!(!is_valid_id("48291573"));
        assert_eq!(new_uuid().len(), 36);
    }
}
