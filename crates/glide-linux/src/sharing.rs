//! Preferences › Sharing: this computer's own Glide host, a systemd user
//! service (`glide-host.service`), driven through its control socket.

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

pub const UNIT: &str = "glide-host.service";

/// Where the service listens: `$XDG_RUNTIME_DIR/glide/control.sock`.
pub fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(dir) => dir.join("glide").join("control.sock"),
        None => crate::store::config_dir().join("control.sock"),
    }
}

/// One request to the service, off the main thread.
pub async fn control(req: Value) -> Result<Value, String> {
    let r = gio::spawn_blocking(move || -> Result<Value, String> {
        let not_running = |_| "Glide's sharing service isn't running.".to_string();
        let mut conn = std::os::unix::net::UnixStream::connect(socket_path()).map_err(not_running)?;
        conn.set_read_timeout(Some(Duration::from_secs(15))).map_err(|e| e.to_string())?;
        conn.write_all(format!("{req}\n").as_bytes()).map_err(not_running)?;
        let mut line = String::new();
        BufReader::new(&conn).read_line(&mut line).map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
        match v.get("error").and_then(Value::as_str) {
            Some(e) if v.get("id").is_none() => Err(e.to_string()),
            _ => Ok(v),
        }
    })
    .await;
    r.unwrap_or_else(|_| Err("The request failed.".into()))
}

/// Runs a command; returns whether it succeeded and what it printed.
pub async fn run(argv: &[&str]) -> (bool, String) {
    let args: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsStr::new).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_MERGE;
    match gio::Subprocess::newv(&args, flags) {
        Ok(p) => {
            let out = p.communicate_utf8_future(None).await.ok().and_then(|(o, _)| o).map(|s| s.to_string()).unwrap_or_default();
            (p.is_successful(), out.trim().to_string())
        }
        Err(e) => (false, e.to_string()),
    }
}

/// Whether the service is set to start with the session, or runs now.
pub async fn service_enabled() -> bool {
    let (enabled, _) = run(&["systemctl", "--user", "--quiet", "is-enabled", UNIT]).await;
    if enabled {
        return true;
    }
    run(&["systemctl", "--user", "--quiet", "is-active", UNIT]).await.0
}

/// "Used 5 min ago", as the PC's Glide window words it.
fn used(last_seen: u64, now: u64) -> String {
    if last_seen == 0 {
        return "Never used".into();
    }
    let s = now.saturating_sub(last_seen);
    match s {
        0..120 => "Used just now".into(),
        120..3600 => format!("Used {} min ago", (s + 30) / 60),
        3600..86_400 => format!("Used {} h ago", (s + 1800) / 3600),
        _ => {
            let d = (s + 43_200) / 86_400;
            if d == 1 { "Used yesterday".into() } else { format!("Used {d} days ago") }
        }
    }
}

pub struct SharingPage {
    pub page: adw::PreferencesPage,
    dialog: glib::WeakRef<adw::PreferencesDialog>,
    switch: adw::SwitchRow,
    info: adw::PreferencesGroup,
    id_row: adw::ActionRow,
    password_row: adw::ActionRow,
    password_button: gtk::Button,
    allow_row: adw::SwitchRow,
    session_group: adw::PreferencesGroup,
    session_row: adw::ActionRow,
    devices: adw::PreferencesGroup,
    device_rows: RefCell<Vec<adw::PreferencesRow>>,
    status: RefCell<Option<Value>>,
    /// The switch is being set from the service's state, not by a person.
    syncing: Cell<bool>,
    busy: Cell<bool>,
    starting_since: Cell<i64>,
    not_installed: Cell<bool>,
}

impl SharingPage {
    pub fn new(dialog: &adw::PreferencesDialog) -> Rc<SharingPage> {
        let page = adw::PreferencesPage::builder().title("Sharing").icon_name("preferences-system-sharing-symbolic").name("sharing").build();

        let top = adw::PreferencesGroup::new();
        let switch = adw::SwitchRow::builder().title("Share this computer").use_markup(false).build();
        top.add(&switch);
        page.add(&top);

        let info = adw::PreferencesGroup::builder().visible(false).build();
        let id_row = adw::ActionRow::builder().title("This computer's ID").subtitle("–").build();
        id_row.add_css_class("property");
        id_row.set_subtitle_selectable(true);
        let copy = gtk::Button::builder().icon_name("edit-copy-symbolic").tooltip_text("Copy").valign(gtk::Align::Center).css_classes(["flat"]).build();
        id_row.add_suffix(&copy);
        info.add(&id_row);
        let password_row = adw::ActionRow::builder().title("Password").build();
        let password_button = gtk::Button::builder().label("Change").valign(gtk::Align::Center).build();
        password_row.add_suffix(&password_button);
        info.add(&password_row);
        let allow_row = adw::SwitchRow::builder().title("Allow new devices to pair").build();
        info.add(&allow_row);
        page.add(&info);

        let session_group = adw::PreferencesGroup::builder().visible(false).build();
        let session_row = adw::ActionRow::builder().title("Connected").use_markup(false).build();
        let disconnect = gtk::Button::builder().label("Disconnect").valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
        session_row.add_suffix(&disconnect);
        session_group.add(&session_row);
        page.add(&session_group);

        let devices = adw::PreferencesGroup::builder().title("Paired Devices").visible(false).build();
        page.add(&devices);

        let me = Rc::new(SharingPage {
            page,
            dialog: dialog.downgrade(),
            switch,
            info,
            id_row,
            password_row,
            password_button: password_button.clone(),
            allow_row,
            session_group,
            session_row,
            devices,
            device_rows: RefCell::new(Vec::new()),
            status: RefCell::new(None),
            syncing: Cell::new(false),
            busy: Cell::new(false),
            starting_since: Cell::new(0),
            not_installed: Cell::new(false),
        });

        let weak = Rc::downgrade(&me);
        me.switch.connect_active_notify(move |s| {
            if let Some(me) = weak.upgrade() {
                if !me.syncing.get() {
                    me.set_sharing(s.is_active());
                }
            }
        });
        let weak = Rc::downgrade(&me);
        copy.connect_clicked(move |_| {
            let Some(me) = weak.upgrade() else { return };
            let id = me.status.borrow().as_ref().and_then(|s| s["id"].as_str().map(crate::store::digits));
            if let (Some(id), Some(display)) = (id, gtk::gdk::Display::default()) {
                display.clipboard().set_text(&id);
                me.toast("ID copied");
            }
        });
        let weak = Rc::downgrade(&me);
        password_button.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.ask_password();
            }
        });
        let weak = Rc::downgrade(&me);
        me.allow_row.connect_active_notify(move |r| {
            if let Some(me) = weak.upgrade() {
                if !me.syncing.get() {
                    me.send(json!({"cmd": "set_allow_new", "value": r.is_active()}));
                }
            }
        });
        let weak = Rc::downgrade(&me);
        disconnect.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.send(json!({"cmd": "disconnect"}));
            }
        });

        // Follow the service while the dialog is open.
        me.refresh();
        let weak = Rc::downgrade(&me);
        glib::timeout_add_local(Duration::from_secs(2), move || match weak.upgrade() {
            Some(me) if me.dialog.upgrade().is_some() => {
                me.refresh();
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
        me
    }

    fn toast(&self, text: &str) {
        if let Some(d) = self.dialog.upgrade() {
            d.add_toast(adw::Toast::new(text));
        }
    }

    fn send(self: &Rc<Self>, req: Value) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            match control(req).await {
                Ok(v) if v.get("error").is_some() => me.toast(v["error"].as_str().unwrap_or("Something went wrong.")),
                Ok(v) => me.show(Some(v)),
                Err(e) => me.toast(&e),
            }
        });
    }

    pub fn refresh(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let me = self.clone();
        glib::spawn_future_local(async move {
            match control(json!({"cmd": "status"})).await {
                Ok(v) => {
                    // A sharing service built without a relay listens on the one in Preferences.
                    let relay = crate::app::get().store.borrow().settings.relay_or_default();
                    if v["built_in_relay"].as_bool() == Some(false) && glide_core::is_relay(&relay) && v["relay"].as_str() != Some(relay.as_str()) {
                        me.send(json!({"cmd": "set_relay", "url": relay}));
                    } else {
                        me.show(Some(v));
                    }
                }
                Err(_) => {
                    let on = service_enabled().await;
                    if !on && me.starting_since.get() == 0 {
                        me.status.replace(None);
                    }
                    me.show(None);
                    me.sync_switch(on || me.starting_since.get() != 0);
                }
            }
        });
    }

    fn sync_switch(&self, on: bool) {
        if self.switch.is_active() != on {
            self.syncing.set(true);
            self.switch.set_active(on);
            self.syncing.set(false);
        }
    }

    /// Shows the service's state (`None` when it isn't answering).
    fn show(self: &Rc<Self>, status: Option<Value>) {
        let running = status.is_some();
        if running {
            self.starting_since.set(0);
            self.not_installed.set(false);
            self.sync_switch(true);
            self.status.replace(status.clone());
        }
        let subtitle = match &status {
            Some(s) => {
                if let Some(p) = s["problem"].as_str().filter(|p| !p.is_empty()) {
                    p.to_string()
                } else if s["built_in_relay"].as_bool() == Some(false) && !glide_core::is_relay(s["relay"].as_str().unwrap_or("")) {
                    "Enter your relay's address in Advanced".into()
                } else if let Some(name) = s["session"]["name"].as_str() {
                    format!("Connected to {name}")
                } else if s["online"].as_bool() == Some(true) {
                    let has_devices = s["devices"].as_array().is_some_and(|d| !d.is_empty());
                    if s["has_password"].as_bool() == Some(true) || has_devices {
                        "Ready for connections".into()
                    } else {
                        "Set a password to pair your devices".into()
                    }
                } else {
                    "Offline, retrying…".into()
                }
            }
            None if self.not_installed.get() => "Glide's sharing service isn't installed. Run install.sh again.".into(),
            None if self.starting_since.get() != 0 => {
                if glib::monotonic_time() - self.starting_since.get() > 20_000_000 {
                    "Glide's sharing service didn't start.".into()
                } else {
                    "Starting…".into()
                }
            }
            None => String::new(),
        };
        self.switch.set_subtitle(&subtitle);
        let Some(s) = status else {
            self.info.set_visible(false);
            self.session_group.set_visible(false);
            self.devices.set_visible(false);
            return;
        };
        self.info.set_visible(true);
        self.id_row.set_subtitle(s["id"].as_str().unwrap_or("–"));
        let has_password = s["has_password"].as_bool() == Some(true);
        self.password_row.set_subtitle(if has_password { "Password is set" } else { "Not set" });
        self.password_button.set_label(if has_password { "Change" } else { "Set" });
        self.syncing.set(true);
        self.allow_row.set_active(s["allow_new_devices"].as_bool().unwrap_or(true));
        self.syncing.set(false);

        match s["session"]["name"].as_str() {
            Some(name) => {
                self.session_row.set_title(&format!("Connected to {name}"));
                let via = match s["session"]["path"].as_str() {
                    Some("relay") => "Through the relay",
                    Some("direct") => "Direct connection",
                    Some("lan") => "On the local network",
                    _ => "",
                };
                self.session_row.set_subtitle(via);
                self.session_group.set_visible(true);
            }
            None => self.session_group.set_visible(false),
        }

        for row in self.device_rows.take() {
            self.devices.remove(&row);
        }
        let now = crate::store::now_unix().max(0) as u64;
        let mut rows = Vec::new();
        let list = s["devices"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            let row = adw::ActionRow::builder().title("No devices yet.").build();
            row.add_css_class("dim-label");
            self.devices.add(&row);
            rows.push(row.upcast());
        }
        for d in list {
            let name = d["name"].as_str().unwrap_or("").to_string();
            let key = d["key"].as_str().unwrap_or("").to_string();
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&name).as_str())
                .subtitle(used(d["last_seen"].as_u64().unwrap_or(0), now))
                .build();
            let remove = gtk::Button::builder().label("Remove").valign(gtk::Align::Center).build();
            let weak = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.send(json!({"cmd": "forget", "key": key}));
                }
            });
            row.add_suffix(&remove);
            self.devices.add(&row);
            rows.push(row.upcast());
        }
        self.devices.set_visible(true);
        self.device_rows.replace(rows);
    }

    /// Turns the service on or off for this user.
    fn set_sharing(self: &Rc<Self>, on: bool) {
        self.busy.set(true);
        let me = self.clone();
        glib::spawn_future_local(async move {
            let verb = if on { "enable" } else { "disable" };
            let (ok, out) = run(&["systemctl", "--user", verb, "--now", UNIT]).await;
            me.busy.set(false);
            if ok {
                if on {
                    me.starting_since.set(glib::monotonic_time());
                } else {
                    me.starting_since.set(0);
                    me.status.replace(None);
                }
                me.not_installed.set(false);
                me.show(None);
                me.refresh();
                return;
            }
            eprintln!("glide: systemctl --user {verb} --now {UNIT}: {out}");
            let missing = out.contains("not found") || out.contains("No such file") || out.contains("does not exist");
            me.not_installed.set(on && missing);
            me.starting_since.set(0);
            me.sync_switch(!on);
            me.show(None);
            if !missing {
                me.toast(if on { "Couldn't turn on sharing." } else { "Couldn't turn off sharing." });
            }
        });
    }

    fn ask_password(self: &Rc<Self>) {
        let has = self.status.borrow().as_ref().and_then(|s| s["has_password"].as_bool()).unwrap_or(false);
        let dialog = adw::AlertDialog::new(
            Some(if has { "Change Password" } else { "Set Password" }),
            Some("Your devices ask for it once, the first time they connect."),
        );
        let entry = gtk::PasswordEntry::builder().placeholder_text("New password").show_peek_icon(true).activates_default(true).build();
        let hint = gtk::Label::builder().label("Use at least 6 characters.").xalign(0.0).css_classes(["dim-label", "caption"]).build();
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.append(&entry);
        b.append(&hint);
        dialog.set_extra_child(Some(&b));
        dialog.add_responses(&[("cancel", "Cancel"), ("save", "Save")]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_response_enabled("save", false);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        let d = dialog.clone();
        entry.connect_changed(move |e| d.set_response_enabled("save", e.text().trim().chars().count() >= 6));
        let weak = Rc::downgrade(self);
        let e = entry.clone();
        dialog.connect_response(None, move |_, r| {
            let pw = e.text().to_string();
            e.set_text("");
            if r == "save" {
                if let Some(me) = weak.upgrade() {
                    me.send(json!({"cmd": "set_password", "password": pw}));
                }
            }
        });
        if let Some(parent) = self.dialog.upgrade() {
            dialog.present(Some(&parent));
        }
        entry.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn used_words() {
        assert_eq!(super::used(0, 100), "Never used");
        assert_eq!(super::used(1000, 1030), "Used just now");
        assert_eq!(super::used(1000, 1000 + 600), "Used 10 min ago");
        assert_eq!(super::used(1000, 1000 + 7200), "Used 2 h ago");
        assert_eq!(super::used(1000, 1000 + 90_000), "Used yesterday");
        assert_eq!(super::used(1000, 1000 + 3 * 86_400), "Used 3 days ago");
    }
}
