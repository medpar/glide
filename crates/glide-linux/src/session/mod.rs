//! A session window: one PC's screen, its keyboard and mouse, clipboard,
//! sound and files, the overlay while connecting, and the Session menu.

pub mod audio;
pub mod clipboard;
pub mod video;
pub mod view;

use crate::app;
use crate::store::{self, ClipboardMode, Pc, Resolution, Sound};
use adw::prelude::*;
use glide_client::client::{self, ClientStats, ConnectConfig};
use glide_client::files;
use glide_core::session::PathKind;
use glide_core::{
    ClipItem, Codec, CursorShape, DesktopState, HostInfo, InputEvent, Msg, MouseButton, Platform, keys,
    version_at_least,
};
use gtk::{gdk, gio, glib};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use view::{FrameTimes, VideoView};

const MAX_ATTEMPTS: u32 = 20;

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Connecting(String),
    Password { wrong: bool },
    Reconnecting(u32),
    Failed { code: String, message: Option<String> },
    Connected,
}

/// Why a session ended, as the Mac app words it.
pub fn error_title(code: &str) -> &'static str {
    match code {
        "offline" => "The PC is offline",
        "timeout" => "The PC didn't answer",
        "busy" => "The PC is busy",
        "wrong_password" | "too_many_attempts" => "Too many wrong passwords",
        "pairing_disabled" => "The PC isn't accepting new devices",
        "host_key_mismatch" => "This PC's identity changed",
        "incompatible" => "Glide versions don't match",
        "relay_unreachable" => "No internet connection",
        "closed" => "The session ended",
        "ended_at_pc" => "Someone at the PC ended the session",
        "no_relay" => "Choose a relay",
        "invalid" => "Something's wrong with this PC's settings",
        _ => "The connection was lost",
    }
}

pub fn error_detail(code: &str, message: Option<&str>) -> String {
    match code {
        "offline" => "Make sure the PC is on, awake and connected to the internet, then try again.".into(),
        "timeout" => "The PC was found but didn't respond. Try again in a moment.".into(),
        "busy" => "Another session is starting on the PC. Try again in a moment.".into(),
        "wrong_password" | "too_many_attempts" => {
            "Wait a few minutes, then try again with the password set in Glide on the PC.".into()
        }
        "pairing_disabled" => "Allow new devices to pair in Glide on the PC, then try again.".into(),
        "host_key_mismatch" => "If Glide was reinstalled on the PC, remove this PC and add it again.".into(),
        "incompatible" => "Update Glide on the PC and on this computer.".into(),
        "relay_unreachable" => "Check this computer's internet connection and try again.".into(),
        "closed" => message.filter(|m| !m.is_empty()).unwrap_or("The PC ended the session.").to_string(),
        "ended_at_pc" => "Ctrl was pressed three times on the PC's own keyboard.".into(),
        "no_relay" => "Enter your relay's address in Preferences › Advanced.".into(),
        "invalid" => message.unwrap_or("").to_string(),
        _ => "Check the network on both computers and try again.".into(),
    }
}

fn is_transient(code: &str) -> bool {
    matches!(code, "lost" | "timeout" | "relay_unreachable" | "offline")
}

fn path_title(p: PathKind) -> &'static str {
    match p {
        PathKind::Relay => "WebSocket (Relay)",
        PathKind::Direct => "UDP",
        PathKind::DirectLan => "UDP (Local Direct)",
    }
}

/// The size, Windows DPI scale and refresh rate asked of the PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fit {
    width: u32,
    height: u32,
    scale_percent: u32,
    max_fps: u8,
}

/// The overlay's widgets.
struct Overlay {
    root: gtk::Box,
    stack: gtk::Stack,
    connecting_label: gtk::Label,
    reconnect_detail: gtk::Label,
    password: gtk::PasswordEntry,
    password_error: gtk::Label,
    failed_title: gtk::Label,
    failed_detail: gtk::Label,
    failed_buttons: gtk::Box,
}

/// A file copy in progress at the bottom of the window.
struct TransferBar {
    revealer: gtk::Revealer,
    label: gtk::Label,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
    hide: Rc<RefCell<Option<glib::SourceId>>>,
}

#[derive(Default)]
struct Stats {
    client: ClientStats,
    connected: bool,
    path: Option<PathKind>,
    resolution: String,
    /// Decode, draw and on-screen delays of the frames shown (µs).
    decode_us: Vec<u32>,
    draw_us: Vec<u32>,
    present_us: Vec<u32>,
    drawn: u64,
    latency_ms: Vec<f32>,
}

fn median(v: &[u32]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_unstable();
    Some(s[s.len() / 2] as f64 / 1000.0)
}

fn mean_recent(v: &[u32], n: usize) -> Option<f64> {
    let tail = &v[v.len().saturating_sub(n)..];
    (!tail.is_empty()).then(|| tail.iter().map(|&x| x as f64).sum::<f64>() / tail.len() as f64 / 1000.0)
}

pub struct Session {
    pub pc_id: String,
    pc: RefCell<Pc>,
    pub window: adw::ApplicationWindow,
    toolbar: adw::ToolbarView,
    title: adw::WindowTitle,
    pub view: VideoView,
    toasts: adw::ToastOverlay,
    overlay: Overlay,
    transfer: TransferBar,
    fullscreen_button: gtk::Button,
    actions: gio::SimpleActionGroup,
    display_menu: gio::Menu,

    video: Arc<video::Video>,
    client: RefCell<Option<client::Handle>>,
    /// The current connection's handle, for the decoder's keyframe requests.
    handle_slot: Arc<Mutex<Option<client::Handle>>>,
    audio_slot: Arc<Mutex<Option<Arc<audio::Output>>>>,
    files: RefCell<Option<files::Handle>>,
    files_open: Cell<bool>,
    files_retries: Cell<u32>,
    next_xfer: Cell<u32>,
    transfers: RefCell<HashMap<u32, String>>,
    ui_tx: async_channel::Sender<(u64, client::Event)>,
    files_tx: async_channel::Sender<(u64, files::Event)>,
    generation: Cell<u64>,

    phase: RefCell<Phase>,
    host: RefCell<Option<HostInfo>>,
    platform: Cell<Platform>,
    connected_once: Cell<bool>,
    got_frame: Cell<bool>,
    attempt: Cell<u32>,
    timer: RefCell<Option<glib::SourceId>>,
    waking_until: Cell<i64>,
    auto_unlock_until: Cell<i64>,
    /// This window asked for the Windows sign-in once already.
    asked_sign_in: Cell<bool>,
    closing: Cell<bool>,
    started: Cell<bool>,

    fit_timer: RefCell<Option<glib::SourceId>>,
    last_fit: Cell<Option<Fit>>,
    mouse_seq: Cell<u16>,
    keys_down: RefCell<HashSet<u16>>,
    buttons_down: RefCell<HashSet<u32>>,
    scroll_acc: Cell<(f64, f64)>,
    kinetic: RefCell<Option<glib::SourceId>>,
    cursors: RefCell<HashMap<u64, CursorShape>>,
    cursor: RefCell<Option<(u64, bool)>>,
    cursor_scale: Cell<f64>,
    reveal_timer: RefCell<Option<glib::SourceId>>,
    shortcuts_inhibited: Cell<bool>,

    clipboard: Rc<clipboard::ClipboardSync>,
    stats: RefCell<Stats>,
    info_rows: RefCell<Option<Vec<(String, adw::ActionRow)>>>,
    pub test: Option<crate::testmode::SessionTest>,
}

thread_local! {
    static OPEN: RefCell<HashMap<String, Rc<Session>>> = RefCell::new(HashMap::new());
}

/// Opens (or brings to the front) the session window of a saved PC.
pub fn open(pc_id: &str) -> Option<Rc<Session>> {
    if let Some(s) = OPEN.with(|o| o.borrow().get(pc_id).cloned()) {
        s.window.present();
        return Some(s);
    }
    let pc = app::get().store.borrow().pc(pc_id).cloned()?;
    let s = Session::new(pc);
    OPEN.with(|o| o.borrow_mut().insert(pc_id.to_string(), s.clone()));
    s.window.present();
    Some(s)
}

pub fn find(pc_id: &str) -> Option<Rc<Session>> {
    OPEN.with(|o| o.borrow().get(pc_id).cloned())
}

pub fn all() -> Vec<Rc<Session>> {
    OPEN.with(|o| o.borrow().values().cloned().collect())
}

/// The app's shortcuts are off while a session window has the keyboard.
pub fn update_shortcuts() {
    let capture = all().iter().any(|s| s.live() && s.window.is_active() && !s.closing.get());
    app::set_shortcuts(!capture);
}

pub fn open_count() -> usize {
    OPEN.with(|o| o.borrow().len())
}

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::builder().label(text).wrap(true).justify(gtk::Justification::Center).max_width_chars(44).build();
    for c in classes {
        l.add_css_class(c);
    }
    l
}

fn page(children: &[&gtk::Widget]) -> gtk::Box {
    let b = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .width_request(320)
        .build();
    for c in children {
        b.append(*c);
    }
    b
}

fn buttons(list: &[&gtk::Button]) -> gtk::Box {
    let b = gtk::Box::builder().spacing(8).halign(gtk::Align::Center).margin_top(6).build();
    for x in list {
        b.append(*x);
    }
    b
}

impl Session {
    fn new(pc: Pc) -> Rc<Session> {
        let app = app::get();
        let window = adw::ApplicationWindow::builder()
            .application(&app.adw)
            .title(pc.display_name())
            .default_width(1280)
            .default_height(800)
            .build();
        window.add_css_class("glide-session");
        let (w, h) = default_size(&window);
        window.set_default_size(w, h);

        let title = adw::WindowTitle::new(&pc.display_name(), "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        let menu_button = gtk::MenuButton::builder().icon_name("open-menu-symbolic").tooltip_text("Session").build();
        let fullscreen_button =
            gtk::Button::builder().icon_name("view-fullscreen-symbolic").tooltip_text("Full Screen").build();
        fullscreen_button.set_action_name(Some("session.fullscreen"));
        header.pack_end(&menu_button);
        header.pack_end(&fullscreen_button);

        let view = VideoView::default();
        let offload = gtk::GraphicsOffload::new(Some(&view));
        offload.set_hexpand(true);
        offload.set_vexpand(true);

        // The overlay shown while connecting or after a failure.
        let spinner = gtk::Spinner::builder().spinning(true).width_request(32).height_request(32).build();
        let connecting_label = label("Connecting…", &["title-4"]);
        let cancel1 = gtk::Button::with_label("Cancel");
        let connecting = page(&[spinner.upcast_ref(), connecting_label.upcast_ref(), buttons(&[&cancel1]).upcast_ref()]);

        let password = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
        let password_error = label("That password didn't work. Try again.", &["error"]);
        let cancel2 = gtk::Button::with_label("Cancel");
        let connect2 = gtk::Button::builder().label("Connect").css_classes(["suggested-action"]).build();
        let password_page = page(&[
            label("Enter the PC's password", &["title-2"]).upcast_ref(),
            label("It's set in Glide on the PC. You only need it the first time.", &["dim-label"]).upcast_ref(),
            password.upcast_ref(),
            password_error.upcast_ref(),
            buttons(&[&cancel2, &connect2]).upcast_ref(),
        ]);

        let spinner2 = gtk::Spinner::builder().spinning(true).width_request(32).height_request(32).build();
        let reconnect_detail = label("", &["dim-label", "numeric"]);
        let cancel3 = gtk::Button::with_label("Cancel");
        let reconnecting = page(&[
            spinner2.upcast_ref(),
            label("Connection to the remote PC was lost", &["title-4"]).upcast_ref(),
            reconnect_detail.upcast_ref(),
            buttons(&[&cancel3]).upcast_ref(),
        ]);

        let failed_title = label("", &["title-2"]);
        let failed_detail = label("", &["dim-label"]);
        let failed_buttons = gtk::Box::builder().spacing(8).halign(gtk::Align::Center).margin_top(6).build();
        let failed = page(&[failed_title.upcast_ref(), failed_detail.upcast_ref(), failed_buttons.upcast_ref()]);

        let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
        stack.add_named(&connecting, Some("connecting"));
        stack.add_named(&password_page, Some("password"));
        stack.add_named(&reconnecting, Some("reconnecting"));
        stack.add_named(&failed, Some("failed"));
        let overlay_root = gtk::Box::builder().hexpand(true).vexpand(true).css_classes(["osd", "glide-scrim"]).build();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        overlay_root.append(&stack);

        // File copies.
        let t_label = gtk::Label::builder().ellipsize(gtk::pango::EllipsizeMode::Middle).max_width_chars(48).build();
        let t_progress = gtk::ProgressBar::builder().width_request(220).valign(gtk::Align::Center).build();
        let t_cancel = gtk::Button::builder().icon_name("process-stop-symbolic").tooltip_text("Stop").build();
        t_cancel.add_css_class("flat");
        let t_box = gtk::Box::builder().spacing(12).css_classes(["osd", "toolbar", "glide-transfer"]).build();
        t_box.append(&t_label);
        t_box.append(&t_progress);
        t_box.append(&t_cancel);
        let t_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_bottom(24)
            .child(&t_box)
            .build();

        let content = gtk::Overlay::new();
        content.add_css_class("glide-video");
        content.set_child(Some(&offload));
        content.add_overlay(&overlay_root);
        content.add_overlay(&t_revealer);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&content));

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toasts));
        window.set_content(Some(&toolbar));

        let actions = gio::SimpleActionGroup::new();
        window.insert_action_group("session", Some(&actions));
        let display_menu = gio::Menu::new();
        let menu = gio::Menu::new();
        let s1 = gio::Menu::new();
        s1.append(Some("Send Ctrl+Alt+Del"), Some("session.sas"));
        s1.append(Some("Unlock PC…"), Some("session.unlock"));
        menu.append_section(None, &s1);
        let s2 = gio::Menu::new();
        s2.append_submenu(Some("Display"), &display_menu);
        s2.append(Some("Fit PC to Window"), Some("session.fit"));
        s2.append(Some("Refresh Screen"), Some("session.refresh"));
        menu.append_section(None, &s2);
        let s3 = gio::Menu::new();
        s3.append(Some("Show Connection Information"), Some("session.info"));
        s3.append(Some("Full Screen"), Some("session.fullscreen"));
        menu.append_section(None, &s3);
        let s4 = gio::Menu::new();
        s4.append(Some("Disconnect"), Some("session.disconnect"));
        menu.append_section(None, &s4);
        menu_button.set_menu_model(Some(&menu));

        let (ui_tx, ui_rx) = async_channel::unbounded();
        let (files_tx, files_rx) = async_channel::unbounded();
        let handle_slot: Arc<Mutex<Option<client::Handle>>> = Arc::new(Mutex::new(None));
        let hs = handle_slot.clone();
        let (video, frames_rx) = video::Video::new(
            app.video_caps.clone(),
            Box::new(move || {
                if let Some(h) = hs.lock().unwrap().as_ref() {
                    h.send(client::Cmd::Msg(Msg::RequestKeyframe));
                }
            }),
        );

        let test = crate::testmode::session_test();
        let window_for_focus = window.clone();
        let test_focus = test.is_some();
        let hs2 = handle_slot.clone();
        let clipboard = clipboard::ClipboardSync::new(
            Box::new(move || test_focus || window_for_focus.is_active()),
            Box::new(move |items: Vec<ClipItem>| {
                if let Some(h) = hs2.lock().unwrap().as_ref() {
                    h.send(client::Cmd::Msg(Msg::Clipboard { items }));
                }
            }),
        );

        let session = Rc::new(Session {
            pc_id: pc.id.clone(),
            pc: RefCell::new(pc),
            window: window.clone(),
            toolbar,
            title,
            view: view.clone(),
            toasts,
            overlay: Overlay {
                root: overlay_root,
                stack,
                connecting_label,
                reconnect_detail,
                password: password.clone(),
                password_error,
                failed_title,
                failed_detail,
                failed_buttons,
            },
            transfer: TransferBar {
                revealer: t_revealer,
                label: t_label,
                progress: t_progress,
                cancel: t_cancel.clone(),
                hide: Rc::new(RefCell::new(None)),
            },
            fullscreen_button,
            actions,
            display_menu,
            video,
            client: RefCell::new(None),
            handle_slot,
            audio_slot: Arc::new(Mutex::new(None)),
            files: RefCell::new(None),
            files_open: Cell::new(false),
            files_retries: Cell::new(0),
            next_xfer: Cell::new(1),
            transfers: RefCell::new(HashMap::new()),
            ui_tx,
            files_tx,
            generation: Cell::new(0),
            phase: RefCell::new(Phase::Connecting("Connecting…".into())),
            host: RefCell::new(None),
            platform: Cell::new(Platform::Other),
            connected_once: Cell::new(false),
            got_frame: Cell::new(false),
            attempt: Cell::new(0),
            timer: RefCell::new(None),
            waking_until: Cell::new(0),
            auto_unlock_until: Cell::new(0),
            asked_sign_in: Cell::new(false),
            closing: Cell::new(false),
            started: Cell::new(false),
            fit_timer: RefCell::new(None),
            last_fit: Cell::new(None),
            mouse_seq: Cell::new(0),
            keys_down: RefCell::new(HashSet::new()),
            buttons_down: RefCell::new(HashSet::new()),
            scroll_acc: Cell::new((0.0, 0.0)),
            kinetic: RefCell::new(None),
            cursors: RefCell::new(HashMap::new()),
            cursor: RefCell::new(None),
            cursor_scale: Cell::new(0.0),
            reveal_timer: RefCell::new(None),
            shortcuts_inhibited: Cell::new(false),
            clipboard,
            stats: RefCell::new(Stats::default()),
            info_rows: RefCell::new(None),
            test,
        });

        // Buttons of the overlay.
        for b in [&cancel1, &cancel2, &cancel3] {
            let weak = Rc::downgrade(&session);
            b.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.window.close();
                }
            });
        }
        {
            let weak = Rc::downgrade(&session);
            let submit = move || {
                if let Some(s) = weak.upgrade() {
                    let pw = s.overlay.password.text().to_string();
                    if pw.is_empty() {
                        return;
                    }
                    s.overlay.password.set_text("");
                    if let Some(c) = s.client.borrow().as_ref() {
                        c.send(client::Cmd::Password(pw));
                    }
                    s.set_phase(Phase::Connecting("Pairing with the PC…".into()));
                }
            };
            let submit2 = submit.clone();
            connect2.connect_clicked(move |_| submit());
            password.connect_activate(move |_| submit2());
        }
        {
            let weak = Rc::downgrade(&session);
            t_cancel.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    let ids: Vec<u32> = s.transfers.borrow().keys().copied().collect();
                    if let Some(f) = s.files.borrow().as_ref() {
                        for xfer in ids {
                            f.send(files::Cmd::Cancel { xfer });
                        }
                    }
                }
            });
        }

        session.setup_actions();
        session.setup_input();
        session.setup_window();

        // Events from the connection and decoded frames, on the main thread.
        let weak = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            while let Ok((generation, event)) = ui_rx.recv().await {
                let Some(s) = weak.upgrade() else { break };
                if generation == s.generation.get() {
                    s.on_event(event);
                }
            }
        });
        let weak = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            while let Ok((generation, event)) = files_rx.recv().await {
                let Some(s) = weak.upgrade() else { break };
                if generation == s.generation.get() {
                    s.on_files_event(event);
                }
            }
        });
        let weak = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            while frames_rx.recv().await.is_ok() {
                let Some(s) = weak.upgrade() else { break };
                s.show_frame();
            }
        });

        if session.pc.borrow().start_full_screen {
            window.fullscreen();
        }
        session.show_phase();
        // Connect once the window has its size, so the PC is asked for the right one.
        let weak = Rc::downgrade(&session);
        glib::timeout_add_local_once(std::time::Duration::from_millis(400), move || {
            if let Some(s) = weak.upgrade() {
                s.start();
            }
        });
        session
    }

    fn start(self: &Rc<Self>) {
        if !self.started.replace(true) {
            self.connect();
        }
    }

    fn setup_window(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(s) = weak.upgrade() {
                s.shutdown();
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        self.window.connect_fullscreened_notify(move |w| {
            if let Some(s) = weak.upgrade() {
                let fs = w.is_fullscreen();
                s.toolbar.set_extend_content_to_top_edge(fs);
                s.toolbar.set_reveal_top_bars(!fs);
                s.fullscreen_button.set_icon_name(if fs { "view-restore-symbolic" } else { "view-fullscreen-symbolic" });
                s.fullscreen_button.set_tooltip_text(Some(if fs { "Leave Full Screen" } else { "Full Screen" }));
                s.send_fit(100, false);
            }
        });
        let weak = Rc::downgrade(self);
        self.window.connect_is_active_notify(move |w| {
            let Some(s) = weak.upgrade() else { return };
            if w.is_active() {
                s.sync_lock_keys();
                s.clipboard.focus_in();
                s.inhibit_shortcuts();
            } else {
                s.release_all();
            }
            update_shortcuts();
        });
        let weak = Rc::downgrade(self);
        self.view.connect_resized(move |_, _| {
            if let Some(s) = weak.upgrade() {
                if !s.started.get() {
                    s.start();
                } else {
                    s.send_fit(500, false);
                }
                s.update_cursor();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.connect_realize(move |w| {
            let Some(surface) = w.surface() else { return };
            let weak = weak.clone();
            surface.connect_scale_notify(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.send_fit(200, false);
                    s.update_cursor();
                }
            });
        });
        let weak = Rc::downgrade(self);
        self.view.connect_drawn(move |times, drawn_us, counter| {
            if let Some(s) = weak.upgrade() {
                s.frame_drawn(times, drawn_us, counter);
            }
        });
        // Files dropped on the PC's screen go to the PC.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, x, y| {
            let Some(s) = weak.upgrade() else { return false };
            let Ok(list) = value.get::<gdk::FileList>() else { return false };
            let paths: Vec<std::path::PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
            s.drop_files(paths, x, y)
        });
        self.view.add_controller(drop);
    }

    // MARK: - Connecting

    fn max_fps(&self) -> u8 {
        let hz = self
            .window
            .surface()
            .and_then(|s| gdk::Display::default()?.monitor_at_surface(&s))
            .map(|m| m.refresh_rate())
            .filter(|r| *r > 0)
            .map(|r| (r + 500) / 1000)
            .unwrap_or(60);
        hz.clamp(30, 120) as u8
    }

    /// The desktop size and Windows DPI scale that fill the window at this
    /// screen's sharpness (125 % on a 125 % screen), as the Mac app asks.
    fn fit(&self) -> Option<Fit> {
        let (lw, lh) = if self.window.is_fullscreen() {
            let monitor = self.window.surface().and_then(|s| gdk::Display::default()?.monitor_at_surface(&s));
            match monitor {
                Some(m) => (m.geometry().width() as f64, m.geometry().height() as f64),
                None => (self.view.width() as f64, self.view.height() as f64),
            }
        } else {
            (self.view.width() as f64, self.view.height() as f64)
        };
        if lw < 1.0 || lh < 1.0 {
            return None;
        }
        let max = app::get().store.borrow().settings.max_bitrate_kbps;
        let low_cap = max > 0 && max <= 10_000;
        let mut scale = if low_cap { 1.0 } else { view::surface_scale(&self.window).max(1.0) };
        let (mut pw, mut ph) = (lw * scale, lh * scale);
        let cap = (3840.0 / pw).min(2400.0 / ph).min(1.0);
        if cap < 1.0 {
            pw *= cap;
            ph *= cap;
            scale *= cap;
        }
        let grow = (640.0 / pw).max(480.0 / ph).max(1.0);
        let even = |v: f64| (v.round() as u32).div_ceil(2) * 2;
        Some(Fit {
            width: even(pw * grow),
            height: even(ph * grow),
            scale_percent: ((scale * 100.0).round() as u32).max(100),
            max_fps: self.max_fps(),
        })
    }

    fn config(&self) -> ConnectConfig {
        let app = app::get();
        let store = app.store.borrow();
        let pc = self.pc.borrow();
        let s = &store.settings;
        let mut cfg = ConnectConfig {
            relay: s.relay_or_default(),
            host_id: pc.host_id.clone(),
            identity: store::identity(),
            name: s.device_name_or_default(),
            os: store::os_name(),
            pinned_host_key: pc.pinned_key.clone(),
            password: self.test.as_ref().and_then(|t| t.password()),
            display: pc.display,
            max_fps: self.max_fps(),
            codecs: if s.prefer_hevc && app.video_caps.hevc { vec![Codec::Hevc, Codec::H264] } else { vec![Codec::H264] },
            sound: pc.sound.wire(),
            clipboard: pc.clipboard.wire(),
            max_bitrate_kbps: s.max_bitrate_kbps,
            full_range: true,
            direct: s.allow_direct,
            ..ConnectConfig::default()
        };
        if pc.resolution == Resolution::FitWindow {
            if let Some(f) = self.fit() {
                cfg.resolution = Some((f.width, f.height));
                cfg.scale_percent = f.scale_percent;
                self.last_fit.set(Some(f));
            }
        }
        cfg
    }

    fn connect(self: &Rc<Self>) {
        self.drop_client();
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.got_frame.set(false);
        self.stats.borrow_mut().connected = false;
        self.video.reset();
        let cfg = self.config();
        let video = self.video.clone();
        let audio = self.audio_slot.clone();
        let ui = self.ui_tx.clone();
        let rt = app::runtime().handle().clone();
        let events: Arc<dyn Fn(client::Event) + Send + Sync> = Arc::new(move |e| match e {
            client::Event::Video { header, data, latency_us } => video.push(&header, data, latency_us),
            client::Event::Audio { seq, data } => {
                let a = audio.lock().unwrap().clone();
                if let Some(a) = a {
                    a.receive(seq, &data, &rt);
                }
            }
            client::Event::DisplayVideo { .. } | client::Event::CameraKeyframe | client::Event::Devices { .. } => {}
            other => {
                let _ = ui.try_send((generation, other));
            }
        });
        let handle = client::spawn(app::runtime().handle(), cfg, events);
        *self.handle_slot.lock().unwrap() = Some(handle.clone());
        self.client.replace(Some(handle));
    }

    fn drop_client(&self) {
        if let Some(c) = self.client.take() {
            c.send(client::Cmd::Disconnect);
        }
        *self.handle_slot.lock().unwrap() = None;
        *self.audio_slot.lock().unwrap() = None;
        self.close_files();
        self.clipboard.stop();
        if let Some(t) = self.timer.take() {
            t.remove();
        }
    }

    fn send(&self, cmd: client::Cmd) {
        if let Some(c) = self.client.borrow().as_ref() {
            c.send(cmd);
        }
    }

    fn live(&self) -> bool {
        self.got_frame.get() && self.client.borrow().is_some()
    }

    fn shutdown(self: &Rc<Self>) {
        if self.closing.replace(true) {
            return;
        }
        self.save_thumbnail();
        self.release_all();
        self.drop_client();
        self.video.reset();
        if let Some(t) = self.fit_timer.take() {
            t.remove();
        }
        if let Some(t) = self.kinetic.take() {
            t.remove();
        }
        if let Some(t) = self.reveal_timer.take() {
            t.remove();
        }
        OPEN.with(|o| o.borrow_mut().remove(&self.pc_id));
        update_shortcuts();
        let app = app::get();
        let home_hidden = app.home.borrow().as_ref().map(|h| !h.window.is_visible());
        match home_hidden {
            Some(true) if open_count() == 0 && self.test.is_none() => {
                // The list was closed while this session was open.
                if let Some(h) = app.home.take() {
                    h.window.destroy();
                }
            }
            _ => {
                if let Some(home) = app.home.borrow().as_ref() {
                    home.refresh();
                }
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.got_frame.get()
    }

    fn save_thumbnail(&self) {
        if !self.got_frame.get() || !app::get().store.borrow().settings.show_thumbnails || self.test.is_some() {
            return;
        }
        if let Some(t) = self.view.thumbnail(480) {
            let path = store::thumbnail_path(&self.pc_id);
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = t.save_to_png(&path);
        }
    }

    // MARK: - Events

    fn on_event(self: &Rc<Self>, e: client::Event) {
        match e {
            client::Event::Status { stage, wrong } => {
                if matches!(*self.phase.borrow(), Phase::Reconnecting(_)) && stage != "need_password" {
                    return;
                }
                match stage {
                    "reaching" => self.set_phase(Phase::Connecting("Reaching the PC…".into())),
                    "securing" => self.set_phase(Phase::Connecting("Securing the connection…".into())),
                    "pairing" => self.set_phase(Phase::Connecting("Pairing with the PC…".into())),
                    "need_password" => self.set_phase(Phase::Password { wrong }),
                    _ => {}
                }
            }
            client::Event::Connected { host, host_key, paired_now: _ } => self.connected(host, host_key),
            client::Event::HostInfo(h) => self.apply_host(h),
            client::Event::Cursor { id, visible, shape } => {
                if let Some(shape) = shape {
                    self.cursors.borrow_mut().insert(id, shape);
                }
                self.cursor.replace(Some((id, visible)));
                self.update_cursor();
            }
            client::Event::Clipboard(items) => self.clipboard.remote(items),
            client::Event::Path(p) => {
                self.stats.borrow_mut().path = Some(p);
                self.refresh_info();
            }
            client::Event::Stats(s) => self.on_stats(s),
            client::Event::Disconnected { code, message } => self.ended(code, message),
            client::Event::WakeInfo(adapters) => {
                let wake: Vec<store::WakeAdapter> = adapters.iter().map(store::WakeAdapter::from_wire).collect();
                if wake != self.pc.borrow().wake {
                    self.pc.borrow_mut().wake = wake.clone();
                    app::get().store.borrow_mut().update(&self.pc_id, |p| p.wake = wake);
                }
            }
            _ => {}
        }
    }

    fn connected(self: &Rc<Self>, host: HostInfo, host_key: String) {
        self.connected_once.set(true);
        self.waking_until.set(0);
        let now = store::now_unix();
        let name = host.name.clone();
        {
            let mut pc = self.pc.borrow_mut();
            pc.pinned_key = Some(host_key.clone());
            pc.host_name = name.clone();
            pc.last_connected = Some(now);
        }
        app::get().store.borrow_mut().update(&self.pc_id, |p| {
            p.pinned_key = Some(host_key);
            p.host_name = name;
            p.last_connected = Some(now);
        });
        let display_name = self.pc.borrow().display_name();
        self.window.set_title(Some(&display_name));
        self.title.set_title(&display_name);
        if let Some(home) = app::get().home.borrow().as_ref() {
            home.refresh();
        }
        if !matches!(*self.phase.borrow(), Phase::Reconnecting(_)) {
            self.set_phase(Phase::Connecting("Starting the session…".into()));
        }
        self.platform.set(Platform::of(&host.os));
        self.auto_unlock_until.set(glib::monotonic_time() + 10_000_000);
        let version = host.version.clone();
        self.apply_host(host);
        let pc = self.pc.borrow().clone();
        self.clipboard.start(pc.clipboard);
        if pc.sound == Sound::Here && self.audio_slot.lock().unwrap().is_none() {
            *self.audio_slot.lock().unwrap() = audio::Output::start();
        }
        self.files_retries.set(0);
        self.open_files(&version);
        // PCs before 1.0.3 only fit when asked after connecting.
        if !version_at_least(&version, "1.0.3") {
            self.send_fit(300, true);
        }
    }

    fn apply_host(self: &Rc<Self>, info: HostInfo) {
        if let Some(d) = info.displays.iter().find(|d| d.id == info.active_display).or(info.displays.first()) {
            self.stats.borrow_mut().resolution = format!("{} × {}", d.width, d.height);
            if self.pc.borrow().display != Some(d.id) {
                self.pc.borrow_mut().display = Some(d.id);
                let id = d.id;
                app::get().store.borrow_mut().update(&self.pc_id, |p| p.display = Some(id));
            }
        }
        // Sign in to Windows on connecting: with the saved PIN or password, or
        // by asking for it once. The sign-in screen after a restart from 1.4.0.
        let signed_out = info.desktop == DesktopState::SignedOut;
        let sign_in = info.desktop == DesktopState::Locked || (signed_out && version_at_least(&info.version, "1.4.0"));
        if sign_in && self.platform.get() == Platform::Windows && glib::monotonic_time() < self.auto_unlock_until.get() {
            self.auto_unlock_until.set(0);
            if let Some(secret) = store::unlock_secret(&self.pc_id) {
                self.send(client::Cmd::Msg(Msg::Unlock { secret }));
            } else if !self.asked_sign_in.replace(true) {
                self.ask_sign_in(signed_out);
            }
        }
        // The Display menu.
        self.display_menu.remove_all();
        if info.displays.len() > 1 {
            for d in &info.displays {
                let item = gio::MenuItem::new(Some(&format!("{} ({} × {})", d.name, d.width, d.height)), None);
                item.set_action_and_target_value(Some("session.display"), Some(&d.id.to_variant()));
                self.display_menu.append_item(&item);
            }
        }
        if let Some(a) = self.actions.lookup_action("display") {
            a.change_state(&info.active_display.to_variant());
        }
        self.host.replace(Some(info));
        self.refresh_info();
    }

    fn on_stats(&self, s: ClientStats) {
        let mut st = self.stats.borrow_mut();
        if let Some(h) = &s.host {
            st.resolution = format!("{} × {}", h.width, h.height);
        }
        if s.fps > 0.0 && s.latency_ms > 0.0 {
            st.latency_ms.push(s.latency_ms);
        }
        st.client = s;
        drop(st);
        self.refresh_info();
    }

    fn ended(self: &Rc<Self>, code: &str, message: Option<String>) {
        if self.closing.get() {
            return;
        }
        let was_live = self.got_frame.get();
        self.client.take();
        *self.handle_slot.lock().unwrap() = None;
        *self.audio_slot.lock().unwrap() = None;
        self.close_files();
        self.clipboard.stop();
        self.release_all();
        self.restore_shortcuts();
        self.got_frame.set(false);
        update_shortcuts();
        self.stats.borrow_mut().connected = false;
        if code == "cancelled" {
            return;
        }
        let now = glib::monotonic_time();
        if (code == "offline" || code == "timeout") && now < self.waking_until.get() {
            // Still waking: one more magic packet, and another try.
            crate::wake::wake(&self.pc.borrow().wake);
            self.set_phase(Phase::Connecting("Waking the PC…".into()));
            self.retry_in(5000);
            return;
        }
        let reconnect = self.pc.borrow().reconnect;
        if self.connected_once.get() && is_transient(code) && reconnect && self.attempt.get() < MAX_ATTEMPTS {
            let n = self.attempt.get() + 1;
            self.attempt.set(n);
            self.set_phase(Phase::Reconnecting(n));
            let delay = if n == 1 { 300 } else { n.min(5) * 1000 };
            self.retry_in(delay);
        } else {
            let _ = was_live;
            self.set_phase(Phase::Failed { code: code.to_string(), message });
        }
    }

    fn retry_in(self: &Rc<Self>, ms: u32) {
        if let Some(t) = self.timer.take() {
            t.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(ms as u64), move || {
            if let Some(s) = weak.upgrade() {
                s.timer.take();
                s.connect();
            }
        });
        self.timer.replace(Some(id));
    }

    fn retry(self: &Rc<Self>) {
        self.attempt.set(0);
        self.set_phase(Phase::Connecting("Connecting…".into()));
        self.connect();
    }

    fn wake_and_connect(self: &Rc<Self>) {
        crate::wake::wake(&self.pc.borrow().wake);
        self.waking_until.set(glib::monotonic_time() + 120_000_000);
        self.attempt.set(0);
        self.set_phase(Phase::Connecting("Waking the PC…".into()));
        self.retry_in(4000);
    }

    // MARK: - The overlay

    fn set_phase(self: &Rc<Self>, p: Phase) {
        self.phase.replace(p);
        self.show_phase();
    }

    fn show_phase(self: &Rc<Self>) {
        let o = &self.overlay;
        let phase = self.phase.borrow().clone();
        match &phase {
            Phase::Connected => {
                let weak = Rc::downgrade(self);
                glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
                    if let Some(s) = weak.upgrade() {
                        if *s.phase.borrow() == Phase::Connected {
                            s.overlay.root.set_visible(false);
                        }
                    }
                });
                return;
            }
            Phase::Connecting(text) => {
                o.connecting_label.set_label(text);
                o.stack.set_visible_child_name("connecting");
            }
            Phase::Password { wrong } => {
                if let Some(t) = &self.test {
                    if let (Some(pw), false) = (t.password(), *wrong) {
                        self.send(client::Cmd::Password(pw));
                        return;
                    }
                }
                o.password_error.set_visible(*wrong);
                o.stack.set_visible_child_name("password");
                o.password.grab_focus();
            }
            Phase::Reconnecting(n) => {
                o.reconnect_detail.set_label(&format!("Trying to connect again ({n} of {MAX_ATTEMPTS})"));
                o.stack.set_visible_child_name("reconnecting");
            }
            Phase::Failed { code, message } => {
                o.failed_title.set_label(error_title(code));
                o.failed_detail.set_label(&error_detail(code, message.as_deref()));
                while let Some(c) = o.failed_buttons.first_child() {
                    o.failed_buttons.remove(&c);
                }
                let close = gtk::Button::with_label("Close");
                let weak = Rc::downgrade(self);
                close.connect_clicked(move |_| {
                    if let Some(s) = weak.upgrade() {
                        s.window.close();
                    }
                });
                o.failed_buttons.append(&close);
                let can_wake = !self.pc.borrow().wake.is_empty();
                if code == "host_key_mismatch" {
                    let b = gtk::Button::with_label("Connect Anyway");
                    let weak = Rc::downgrade(self);
                    b.connect_clicked(move |_| {
                        if let Some(s) = weak.upgrade() {
                            s.pc.borrow_mut().pinned_key = None;
                            app::get().store.borrow_mut().update(&s.pc_id, |p| p.pinned_key = None);
                            s.retry();
                        }
                    });
                    o.failed_buttons.append(&b);
                } else {
                    let b = gtk::Button::with_label("Reconnect");
                    let weak = Rc::downgrade(self);
                    b.connect_clicked(move |_| {
                        if let Some(s) = weak.upgrade() {
                            s.retry();
                        }
                    });
                    o.failed_buttons.append(&b);
                    if code == "offline" && can_wake {
                        let w = gtk::Button::builder().label("Wake and Connect").css_classes(["suggested-action"]).build();
                        let weak = Rc::downgrade(self);
                        w.connect_clicked(move |_| {
                            if let Some(s) = weak.upgrade() {
                                s.wake_and_connect();
                            }
                        });
                        o.failed_buttons.append(&w);
                    } else {
                        b.add_css_class("suggested-action");
                    }
                }
                o.stack.set_visible_child_name("failed");
            }
        }
        o.root.set_visible(true);
    }

    // MARK: - Frames

    fn show_frame(self: &Rc<Self>) {
        let Some(frame) = self.video.take() else { return };
        let Some(display) = gdk::Display::default() else { return };
        if let Some(t) = &self.test {
            t.on_frame(&frame);
        }
        let times = FrameTimes { received_us: frame.received_us, decoded_us: frame.decoded_us, network_us: frame.network_us };
        match video::texture(&display, frame.picture) {
            Ok(tex) => {
                let (w, h) = (tex.width(), tex.height());
                let size_changed = self.view.texture().is_none_or(|t| t.width() != w || t.height() != h);
                self.view.set_texture(tex, times);
                if size_changed {
                    self.update_cursor();
                }
                if !self.got_frame.replace(true) {
                    self.first_frame();
                }
            }
            Err(e) => self.video.picture_failed(&e),
        }
    }

    fn first_frame(self: &Rc<Self>) {
        self.attempt.set(0);
        self.stats.borrow_mut().connected = true;
        self.set_phase(Phase::Connected);
        self.view.grab_focus();
        self.sync_lock_keys();
        self.inhibit_shortcuts();
        update_shortcuts();
        if let Some(home) = app::get().home.borrow().as_ref() {
            home.refresh();
        }
        if let Some(t) = &self.test {
            t.first_frame(self);
        }
    }

    fn frame_drawn(&self, times: FrameTimes, drawn_us: i64, counter: i64) {
        if let Some(t) = &self.test {
            t.on_drawn(drawn_us);
        }
        let mut st = self.stats.borrow_mut();
        st.drawn += 1;
        if st.decode_us.len() < 200_000 {
            st.decode_us.push((times.decoded_us - times.received_us).clamp(0, u32::MAX as i64) as u32);
            st.draw_us.push((drawn_us - times.decoded_us).clamp(0, u32::MAX as i64) as u32);
        }
        drop(st);
        // When the compositor shows the frame (presentation-time feedback).
        if counter >= 0 {
            if let Some(clock) = self.view.frame_clock() {
                let decoded = times.decoded_us;
                let weak_view = self.view.downgrade();
                let pc_id = self.pc_id.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
                    let _ = weak_view;
                    if let Some(t) = clock.timings(counter) {
                        // Only when the compositor's presentation clock is ours
                        // (CLOCK_MONOTONIC, as GNOME's is; headless Weston's isn't).
                        let shown = t.presentation_time();
                        if t.is_complete() && shown >= decoded {
                            if let Some(s) = find(&pc_id) {
                                let mut st = s.stats.borrow_mut();
                                if st.present_us.len() < 200_000 {
                                    st.present_us.push((shown - decoded).clamp(0, u32::MAX as i64) as u32);
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    // MARK: - Fitting the PC to the window

    fn send_fit(self: &Rc<Self>, delay_ms: u64, force: bool) {
        if let Some(t) = self.fit_timer.take() {
            t.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(delay_ms), move || {
            let Some(s) = weak.upgrade() else { return };
            s.fit_timer.take();
            if !s.connected_once.get() || s.client.borrow().is_none() {
                return;
            }
            if s.pc.borrow().resolution == Resolution::FitWindow {
                let Some(f) = s.fit() else { return };
                if !force && s.last_fit.get() == Some(f) {
                    return;
                }
                s.last_fit.set(Some(f));
                s.send(client::Cmd::Msg(Msg::ConfigureStream {
                    resolution: Some((f.width, f.height)),
                    scale_percent: f.scale_percent,
                    max_fps: f.max_fps,
                    full_range: true,
                }));
            } else {
                let fps = s.max_fps();
                if !force && s.last_fit.get().is_some_and(|f| f.max_fps == fps) {
                    return;
                }
                s.last_fit.set(Some(Fit { width: 0, height: 0, scale_percent: 0, max_fps: fps }));
                s.send(client::Cmd::Msg(Msg::ConfigureStream {
                    resolution: None,
                    scale_percent: 0,
                    max_fps: fps,
                    full_range: true,
                }));
            }
        });
        self.fit_timer.replace(Some(id));
    }

    // MARK: - Actions

    fn setup_actions(self: &Rc<Self>) {
        let add = |name: &str, f: Box<dyn Fn(&Rc<Session>)>| {
            let a = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(s) = weak.upgrade() {
                    f(&s);
                }
            });
            self.actions.add_action(&a);
        };
        add(
            "sas",
            Box::new(|s| {
                if s.live() {
                    s.send(client::Cmd::Msg(Msg::SecureAttention));
                }
            }),
        );
        add("unlock", Box::new(|s| s.unlock()));
        add(
            "refresh",
            Box::new(|s| {
                s.video.reset();
                s.send(client::Cmd::Msg(Msg::RequestKeyframe));
            }),
        );
        add("info", Box::new(|s| s.show_info()));
        add(
            "fullscreen",
            Box::new(|s| {
                if s.window.is_fullscreen() {
                    s.window.unfullscreen();
                } else {
                    s.window.fullscreen();
                }
            }),
        );
        add("disconnect", Box::new(|s| s.window.close()));

        let fit = gio::SimpleAction::new_stateful(
            "fit",
            None,
            &(self.pc.borrow().resolution == Resolution::FitWindow).to_variant(),
        );
        let weak = Rc::downgrade(self);
        fit.connect_activate(move |a, _| {
            let Some(s) = weak.upgrade() else { return };
            let on = !a.state().and_then(|v| v.get::<bool>()).unwrap_or(true);
            a.set_state(&on.to_variant());
            let mode = if on { Resolution::FitWindow } else { Resolution::Keep };
            s.pc.borrow_mut().resolution = mode;
            app::get().store.borrow_mut().update(&s.pc_id, |p| p.resolution = mode);
            if on {
                s.send_fit(0, true);
            } else if let Some(h) = s.host.borrow().as_ref() {
                s.last_fit.set(None);
                s.send(client::Cmd::Msg(Msg::RestoreResolution { id: h.active_display }));
            }
        });
        self.actions.add_action(&fit);

        let display = gio::SimpleAction::new_stateful("display", Some(glib::VariantTy::UINT32), &0u32.to_variant());
        let weak = Rc::downgrade(self);
        display.connect_activate(move |a, v| {
            let (Some(s), Some(id)) = (weak.upgrade(), v.and_then(|v| v.get::<u32>())) else { return };
            a.set_state(&id.to_variant());
            s.pc.borrow_mut().display = Some(id);
            app::get().store.borrow_mut().update(&s.pc_id, |p| p.display = Some(id));
            s.send(client::Cmd::Msg(Msg::SelectDisplay { id }));
            s.send_fit(300, true);
        });
        self.actions.add_action(&display);

    }

    fn unlock(self: &Rc<Self>) {
        if !self.live() {
            return;
        }
        if let Some(secret) = store::unlock_secret(&self.pc_id) {
            self.send(client::Cmd::Msg(Msg::Unlock { secret }));
            return;
        }
        self.ask_sign_in(false);
    }

    fn ask_sign_in(self: &Rc<Self>, signed_out: bool) {
        let name = self.pc.borrow().display_name();
        let dialog = adw::AlertDialog::new(
            Some(&if signed_out { format!("Sign in to {name}") } else { format!("Unlock {name}") }),
            Some("Enter the PIN or password you use to sign in to Windows."),
        );
        let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
        let remember = gtk::CheckButton::with_label("Remember on this computer");
        remember.set_active(true);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 12);
        b.append(&entry);
        b.append(&remember);
        dialog.set_extra_child(Some(&b));
        dialog.add_responses(&[("cancel", "Cancel"), ("unlock", if signed_out { "Sign In" } else { "Unlock" })]);
        dialog.set_response_appearance("unlock", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("unlock"));
        dialog.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            let Some(s) = weak.upgrade() else { return };
            let secret = entry.text().to_string();
            if response == "unlock" && !secret.is_empty() {
                if remember.is_active() {
                    store::set_unlock_secret(&s.pc_id, Some(&secret));
                }
                s.send(client::Cmd::Msg(Msg::Unlock { secret }));
            }
            s.view.grab_focus();
        });
        dialog.present(Some(&self.window));
    }

    // MARK: - Connection information

    fn info_values(&self) -> Vec<(String, String)> {
        let st = self.stats.borrow();
        let c = &st.client;
        let live = st.connected;
        let ms = |v: f32| if live && v > 0.0 { format!("{} ms", v.round() as i64) } else { "–".into() };
        let ms1 = |v: Option<f64>| match v {
            Some(v) if live => format!("{v:.1} ms"),
            _ => "–".into(),
        };
        let bandwidth = if !live {
            "–".to_string()
        } else if c.kbps >= 1000 {
            format!("{:.1} Mbps", c.kbps as f64 / 1000.0)
        } else {
            format!("{} kbps", c.kbps)
        };
        vec![
            ("Remote PC".into(), self.pc.borrow().display_name()),
            (
                "Transport Protocol".into(),
                if live { st.path.map(path_title).unwrap_or("WebSocket (Relay)").to_string() } else { "Not connected".into() },
            ),
            ("Round-Trip Time (RTT)".into(), ms(c.rtt_ms)),
            ("Latency".into(), ms(c.latency_ms)),
            ("Bandwidth".into(), bandwidth),
            ("Resolution".into(), if st.resolution.is_empty() { "–".into() } else { st.resolution.clone() }),
            ("Frame Rate".into(), if live { format!("{} fps", c.fps.round() as i64) } else { "–".into() }),
            ("Encoder".into(), c.host.as_ref().map(|h| h.encoder.clone()).filter(|e| !e.is_empty()).unwrap_or("–".into())),
            ("Decoder".into(), self.video.backend().map(|b| b.title().to_string()).unwrap_or("–".into())),
            ("Decode".into(), ms1(mean_recent(&st.decode_us, 60))),
            ("Display".into(), ms1(mean_recent(&st.present_us, 60).or(mean_recent(&st.draw_us, 60)))),
        ]
    }

    pub fn show_info(self: &Rc<Self>) {
        let page = adw::PreferencesPage::new();
        let groups = [("Connection", 2usize), ("Network", 3), ("Display", 6)];
        let values = self.info_values();
        let mut rows = Vec::new();
        let mut i = 0;
        for (title, n) in groups {
            let g = adw::PreferencesGroup::builder().title(title).build();
            for _ in 0..n {
                let (k, v) = &values[i];
                let row = adw::ActionRow::builder().title(k.as_str()).subtitle(v.as_str()).use_markup(false).build();
                row.add_css_class("property");
                row.set_subtitle_selectable(true);
                g.add(&row);
                rows.push((k.clone(), row));
                i += 1;
            }
            page.add(&g);
        }
        let header = adw::HeaderBar::new();
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&header);
        tv.set_content(Some(&page));
        let dialog = adw::Dialog::builder().title("Connection Information").content_width(360).content_height(620).child(&tv).build();
        self.info_rows.replace(Some(rows));
        let weak = Rc::downgrade(self);
        dialog.connect_closed(move |_| {
            if let Some(s) = weak.upgrade() {
                s.info_rows.replace(None);
                s.view.grab_focus();
            }
        });
        dialog.present(Some(&self.window));
    }

    fn refresh_info(&self) {
        let rows = self.info_rows.borrow();
        let Some(rows) = rows.as_ref() else { return };
        let values = self.info_values();
        for ((_, row), (_, v)) in rows.iter().zip(values.iter()) {
            row.set_subtitle(v);
        }
    }

    // MARK: - Input

    fn setup_input(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, keyval, keycode, state| match weak.upgrade() {
            Some(s) => s.key(keyval, keycode, state, true),
            None => glib::Propagation::Proceed,
        });
        let weak = Rc::downgrade(self);
        keys.connect_key_released(move |_, keyval, keycode, state| {
            if let Some(s) = weak.upgrade() {
                s.key(keyval, keycode, state, false);
            }
        });
        self.window.add_controller(keys);

        let legacy = gtk::EventControllerLegacy::new();
        let weak = Rc::downgrade(self);
        legacy.connect_event(move |_, event| match weak.upgrade() {
            Some(s) => s.pointer_event(event),
            None => glib::Propagation::Proceed,
        });
        self.view.add_controller(legacy);

        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::KINETIC,
        );
        let weak = Rc::downgrade(self);
        scroll.connect_scroll_begin(move |_| {
            if let Some(s) = weak.upgrade() {
                if let Some(t) = s.kinetic.take() {
                    t.remove();
                }
            }
        });
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |c, dx, dy| {
            if let Some(s) = weak.upgrade() {
                if s.live() {
                    s.scroll(c.unit(), dx, dy);
                }
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(self);
        scroll.connect_decelerate(move |_, vx, vy| {
            if let Some(s) = weak.upgrade() {
                s.kinetic_scroll(vx, vy);
            }
        });
        self.view.add_controller(scroll);

        // In full screen the header bar slides in at the top edge.
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, _, y| {
            if let Some(s) = weak.upgrade() {
                s.reveal_bar(y);
            }
        });
        self.window.add_controller(motion);
    }

    fn reveal_bar(self: &Rc<Self>, y: f64) {
        if !self.window.is_fullscreen() {
            return;
        }
        if y <= 2.0 {
            if let Some(t) = self.reveal_timer.take() {
                t.remove();
            }
            self.toolbar.set_reveal_top_bars(true);
        } else if y > 80.0 && self.toolbar.reveals_top_bars() && self.reveal_timer.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let id = glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                if let Some(s) = weak.upgrade() {
                    s.reveal_timer.take();
                    if s.window.is_fullscreen() {
                        s.toolbar.set_reveal_top_bars(false);
                    }
                }
            });
            self.reveal_timer.replace(Some(id));
        }
    }

    /// A key on this keyboard: `keycode` is the hardware code (evdev + 8).
    fn key(self: &Rc<Self>, keyval: gdk::Key, keycode: u32, state: gdk::ModifierType, down: bool) -> glib::Propagation {
        if !self.live() || self.window.visible_dialog().is_some() || !self.view.has_focus() {
            return glib::Propagation::Proceed;
        }
        let mods = state & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK | gdk::ModifierType::SHIFT_MASK);
        if keyval == gdk::Key::F11 && mods.is_empty() {
            if down {
                self.actions.activate_action("fullscreen", None);
            }
            return glib::Propagation::Stop;
        }
        self.send_key(keycode, down);
        glib::Propagation::Stop
    }

    pub fn send_key(&self, keycode: u32, down: bool) {
        let Some(sc) = keycode.checked_sub(8).and_then(|c| u16::try_from(c).ok()).and_then(keys::evdev_to_set1) else {
            return;
        };
        let sc = if self.platform.get() == Platform::Mac { keys::swap_ctrl_meta(sc) } else { sc };
        if down {
            self.keys_down.borrow_mut().insert(sc);
        } else if !self.keys_down.borrow_mut().remove(&sc) {
            return;
        }
        self.send(client::Cmd::Input(InputEvent::Key { scancode: sc, down }));
    }

    fn release_all(&self) {
        let had = !self.keys_down.borrow().is_empty() || !self.buttons_down.borrow().is_empty();
        self.keys_down.borrow_mut().clear();
        self.buttons_down.borrow_mut().clear();
        if had {
            self.send(client::Cmd::Input(InputEvent::ReleaseAll));
        }
    }

    fn sync_lock_keys(&self) {
        if !self.live() {
            return;
        }
        let Some(kb) = gdk::Display::default().and_then(|d| d.default_seat()).and_then(|s| s.keyboard()) else { return };
        self.send(client::Cmd::Input(InputEvent::LockKeys { caps: kb.is_caps_locked(), num: kb.is_num_locked() }));
    }

    fn inhibit_shortcuts(&self) {
        if !self.live() || !self.window.is_active() || self.shortcuts_inhibited.get() {
            return;
        }
        // GDK needs a seat to ask for it (headless compositors may have none).
        if gdk::Display::default().and_then(|d| d.default_seat()).is_none() {
            return;
        }
        if let Some(t) = self.window.surface().and_downcast::<gdk::Toplevel>() {
            t.inhibit_system_shortcuts(None::<&gdk::Event>);
            self.shortcuts_inhibited.set(true);
        }
    }

    fn restore_shortcuts(&self) {
        if self.shortcuts_inhibited.replace(false) {
            if let Some(t) = self.window.surface().and_downcast::<gdk::Toplevel>() {
                t.restore_system_shortcuts();
            }
        }
    }

    fn button(&self, gdk_button: u32) -> Option<MouseButton> {
        let swap = self.pc.borrow().swap_mouse_buttons;
        Some(match gdk_button {
            1 if swap => MouseButton::Right,
            1 => MouseButton::Left,
            3 if swap => MouseButton::Left,
            3 => MouseButton::Right,
            2 => MouseButton::Middle,
            8 => MouseButton::Back,
            9 => MouseButton::Forward,
            _ => return None,
        })
    }

    fn pointer_event(self: &Rc<Self>, event: &gdk::Event) -> glib::Propagation {
        if !self.live() {
            return glib::Propagation::Proceed;
        }
        match event.event_type() {
            gdk::EventType::ButtonPress | gdk::EventType::ButtonRelease => {
                let down = event.event_type() == gdk::EventType::ButtonPress;
                let Some(b) = event.downcast_ref::<gdk::ButtonEvent>() else { return glib::Propagation::Proceed };
                let Some((x, y)) = event.position().and_then(|(x, y)| self.view.from_surface(x, y)) else {
                    return glib::Propagation::Proceed;
                };
                if down {
                    self.view.grab_focus();
                }
                let Some(button) = self.button(b.button()) else { return glib::Propagation::Stop };
                let (rx, ry) = self.view.to_remote(x, y);
                if down {
                    self.buttons_down.borrow_mut().insert(b.button());
                } else if !self.buttons_down.borrow_mut().remove(&b.button()) {
                    return glib::Propagation::Stop;
                }
                self.send(client::Cmd::Input(InputEvent::MouseButton { button, down, x: rx, y: ry }));
                glib::Propagation::Stop
            }
            gdk::EventType::MotionNotify => {
                if let Some((x, y)) = event.position().and_then(|(x, y)| self.view.from_surface(x, y)) {
                    self.mouse_to(x, y, true);
                }
                glib::Propagation::Proceed
            }
            _ => glib::Propagation::Proceed,
        }
    }

    pub fn mouse_to(&self, x: f64, y: f64, lossy: bool) {
        let (rx, ry) = self.view.to_remote(x, y);
        let seq = self.mouse_seq.get().wrapping_add(1);
        self.mouse_seq.set(seq);
        let e = InputEvent::MouseMove { x: rx, y: ry, seq };
        self.send(if lossy { client::Cmd::InputLossy(e) } else { client::Cmd::Input(e) });
    }

    /// A move to (x, y), 0…1 of the PC's screen (test runs).
    pub fn move_to(&self, x: f64, y: f64) {
        let (rx, ry) = ((x.clamp(0.0, 1.0) * 65535.0) as u16, (y.clamp(0.0, 1.0) * 65535.0) as u16);
        let seq = self.mouse_seq.get().wrapping_add(1);
        self.mouse_seq.set(seq);
        self.send(client::Cmd::Input(InputEvent::MouseMove { x: rx, y: ry, seq }));
    }

    /// The left button at (x, y), 0…1 of the PC's screen (test runs).
    pub fn press(&self, x: f64, y: f64, down: bool) {
        let (rx, ry) = ((x.clamp(0.0, 1.0) * 65535.0) as u16, (y.clamp(0.0, 1.0) * 65535.0) as u16);
        self.send(client::Cmd::Input(InputEvent::MouseButton { button: MouseButton::Left, down, x: rx, y: ry }));
    }

    /// Wheel notches (test runs).
    pub fn scroll_by(&self, dx: f64, dy: f64) {
        self.scroll(gdk::ScrollUnit::Wheel, dx, dy);
    }

    pub fn select_display(&self, id: u32) {
        self.actions.activate_action("display", Some(&id.to_variant()));
    }

    /// Wheel notches are 120 units; touchpad pixels are 3, as on the Mac.
    fn scroll(&self, unit: gdk::ScrollUnit, dx: f64, dy: f64) {
        let per = if unit == gdk::ScrollUnit::Surface { 3.0 } else { 120.0 };
        let (ax, ay) = self.scroll_acc.get();
        // GTK's +dy scrolls down; the PC's +dy scrolls up.
        let (ax, ay) = (ax + dx * per, ay - dy * per);
        let (sx, sy) = (ax.trunc(), ay.trunc());
        self.scroll_acc.set((ax - sx, ay - sy));
        if sx != 0.0 || sy != 0.0 {
            self.send(client::Cmd::Input(InputEvent::Wheel {
                dx: sx.clamp(i16::MIN as f64, i16::MAX as f64) as i16,
                dy: sy.clamp(i16::MIN as f64, i16::MAX as f64) as i16,
            }));
        }
    }

    /// After a touchpad flick, keep scrolling and slow down, as GNOME apps do.
    fn kinetic_scroll(self: &Rc<Self>, vx: f64, vy: f64) {
        if let Some(t) = self.kinetic.take() {
            t.remove();
        }
        if !self.live() || (vx.abs() < 50.0 && vy.abs() < 50.0) {
            return;
        }
        let v = Rc::new(Cell::new((vx, vy)));
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
            let Some(s) = weak.upgrade() else { return glib::ControlFlow::Break };
            let (vx, vy) = v.get();
            let dt = 0.016;
            s.scroll(gdk::ScrollUnit::Surface, vx * dt, vy * dt);
            let decay = 0.92;
            let (nx, ny) = (vx * decay, vy * decay);
            v.set((nx, ny));
            if nx.abs() < 20.0 && ny.abs() < 20.0 {
                s.kinetic.take();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        self.kinetic.replace(Some(id));
    }

    // MARK: - The PC's cursor

    fn update_cursor(&self) {
        let Some((id, visible)) = *self.cursor.borrow() else { return };
        if !visible {
            self.view.set_cursor(gdk::Cursor::from_name("none", None).as_ref());
            return;
        }
        let cursors = self.cursors.borrow();
        let Some(shape) = cursors.get(&id) else { return };
        let scale = self.view.picture_scale();
        self.cursor_scale.set(scale);
        if let Some(c) = cursor_from_shape(shape, scale) {
            self.view.set_cursor(Some(&c));
        }
    }

    // MARK: - Files

    fn open_files(self: &Rc<Self>, pc_version: &str) {
        if self.files.borrow().is_some() || !version_at_least(pc_version, glide_core::FILES_SINCE) {
            return;
        }
        let mut cfg = self.config();
        cfg.password = None;
        let tx = self.files_tx.clone();
        let generation = self.generation.get();
        let events: Arc<dyn Fn(files::Event) + Send + Sync> = Arc::new(move |e| {
            let _ = tx.try_send((generation, e));
        });
        self.files.replace(Some(files::spawn(app::runtime().handle(), cfg, events)));
    }

    fn close_files(&self) {
        self.files.take();
        self.files_open.set(false);
        self.transfers.borrow_mut().clear();
        self.transfer.revealer.set_reveal_child(false);
    }

    fn on_files_event(self: &Rc<Self>, e: files::Event) {
        match e {
            files::Event::Open => {
                self.files_open.set(true);
                self.files_retries.set(0);
            }
            files::Event::Closed { reason } => {
                eprintln!("glide: file transfer closed: {reason}");
                let busy = !self.transfers.borrow().is_empty();
                self.close_files();
                if busy {
                    self.show_status("File copy stopped: the connection to the PC was lost", None, 5);
                }
                let version = self.host.borrow().as_ref().map(|h| h.version.clone());
                if let (Some(v), true) = (version, self.client.borrow().is_some() && self.files_retries.get() < 5) {
                    self.files_retries.set(self.files_retries.get() + 1);
                    let weak = Rc::downgrade(self);
                    glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
                        if let Some(s) = weak.upgrade() {
                            if s.client.borrow().is_some() {
                                s.open_files(&v);
                            }
                        }
                    });
                }
            }
            files::Event::Progress { xfer, sent, total } => {
                let label = self.transfers.borrow().get(&xfer).cloned();
                if let (Some(l), true) = (label, total > 0) {
                    let f = sent as f64 / total as f64;
                    self.show_status(&format!("{l} {} %", (f * 100.0) as u32), Some(f), 0);
                }
            }
            files::Event::Done { xfer, place } => {
                if self.transfers.borrow_mut().remove(&xfer).is_some() {
                    if place == "clipboard" {
                        self.transfer.revealer.set_reveal_child(false);
                    } else {
                        self.show_status(&format!("Copied to {place} on the PC"), None, 3);
                    }
                }
            }
            files::Event::Failed { xfer, reason } => {
                if self.transfers.borrow_mut().remove(&xfer).is_some() {
                    if reason == "Cancelled" {
                        self.transfer.revealer.set_reveal_child(false);
                    } else {
                        self.show_status(&format!("Couldn't copy the files: {reason}"), None, 5);
                    }
                }
            }
            _ => {}
        }
    }

    fn drop_files(self: &Rc<Self>, paths: Vec<std::path::PathBuf>, x: f64, y: f64) -> bool {
        if paths.is_empty() || !self.live() || !self.files_open.get() {
            if self.live() && !self.files_open.get() {
                self.toasts.add_toast(adw::Toast::new("Update Glide on the PC to copy files to it"));
            }
            return false;
        }
        let what = if paths.len() == 1 {
            format!("“{}”", paths[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
        } else {
            format!("{} items", paths.len())
        };
        // Files land where they were dropped, as on the PC itself.
        self.mouse_to(x, y, false);
        let xfer = self.next_xfer.get();
        self.next_xfer.set(xfer + 1);
        let label = format!("Copying {what} to the PC…");
        self.transfers.borrow_mut().insert(xfer, label.clone());
        if let Some(f) = self.files.borrow().as_ref() {
            f.send(files::Cmd::Send { xfer, paths, purpose: glide_core::files::Purpose::Drop });
        }
        self.show_status(&label, Some(0.0), 0);
        true
    }

    fn show_status(&self, text: &str, fraction: Option<f64>, hide_after: u32) {
        let t = &self.transfer;
        if let Some(h) = t.hide.take() {
            h.remove();
        }
        t.label.set_label(text);
        t.progress.set_visible(fraction.is_some());
        t.cancel.set_visible(fraction.is_some());
        if let Some(f) = fraction {
            t.progress.set_fraction(f);
        }
        t.revealer.set_reveal_child(true);
        if hide_after > 0 {
            let (r, slot) = (t.revealer.clone(), t.hide.clone());
            let id = glib::timeout_add_local_once(std::time::Duration::from_secs(hide_after as u64), move || {
                slot.take();
                r.set_reveal_child(false);
            });
            t.hide.replace(Some(id));
        }
    }

    // MARK: - Test runs

    pub fn clipboard_sync(&self) -> &Rc<clipboard::ClipboardSync> {
        &self.clipboard
    }

    /// One line with what the session measured, for test runs.
    pub fn report(&self) -> String {
        let st = self.stats.borrow();
        let t = self.video.timings();
        let f = |v: Option<f64>| v.map(|v| format!("{v:.1}")).unwrap_or("-".into());
        let audio = self.audio_slot.lock().unwrap().as_ref().map(|a| a.stats()).unwrap_or_default();
        let lat = {
            let mut l = st.latency_ms.clone();
            l.sort_by(|a, b| a.total_cmp(b));
            l.get(l.len() / 2).map(|v| format!("{v:.1}")).unwrap_or("-".into())
        };
        let tex = self.view.texture();
        format!(
            "TEST renderer={} decoder={} decoded={} drawn={} skipped={} superseded={} decode_ms_median={} draw_ms_median={} present_ms_median={} latency_ms_median={} rtt_ms={:.1} fps={:.1} path={} video={} view={}x{} scale={} fullscreen={} audio_packets={} audio_played_ms={} audio_underruns={} fallbacks={} error={}",
            self.window.renderer().map(|r| r.type_().name().to_string()).unwrap_or("-".into()),
            self.video.backend().map(|b| format!("{b:?}")).unwrap_or("none".into()),
            t.decoded,
            st.drawn,
            t.skipped,
            t.superseded,
            f(median(&st.decode_us)),
            f(median(&st.draw_us)),
            f(median(&st.present_us)),
            lat,
            st.client.rtt_ms,
            st.client.fps,
            st.path.map(|p| format!("{p:?}")).unwrap_or("-".into()),
            tex.map(|t| format!("{}x{}", t.width(), t.height())).unwrap_or("-".into()),
            self.view.width(),
            self.view.height(),
            view::surface_scale(&self.window),
            self.window.is_fullscreen(),
            audio.packets,
            audio.played_ms,
            audio.underruns,
            if t.fallbacks.is_empty() { "-".into() } else { t.fallbacks.join(",") },
            match &*self.phase.borrow() {
                Phase::Failed { code, .. } => code.clone(),
                _ => "none".into(),
            }
        )
    }
}

/// The PC's cursor as this screen's cursor, at the size it has on the PC's picture.
fn cursor_from_shape(shape: &CursorShape, scale: f64) -> Option<gdk::Cursor> {
    let (w, h) = (shape.width as usize, shape.height as usize);
    if w == 0 || h == 0 || shape.rgba.len() < w * h * 4 {
        return None;
    }
    // Shrink a HiDPI cursor so it isn't drawn twice as big (GTK 4.14 shows
    // cursor textures at one pixel per logical pixel).
    let f = if scale > 0.0 && scale < 0.95 { scale } else { 1.0 };
    let (tw, th) = (((w as f64 * f).round() as usize).max(1), ((h as f64 * f).round() as usize).max(1));
    let data = if (tw, th) == (w, h) {
        shape.rgba.clone()
    } else {
        // Box filter on premultiplied values, back to straight alpha.
        let mut out = vec![0u8; tw * th * 4];
        for ty in 0..th {
            for tx in 0..tw {
                let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
                let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
                let mut acc = [0u32; 4];
                let mut n = 0u32;
                for y in y0..y1.min(h) {
                    for x in x0..x1.min(w) {
                        let p = &shape.rgba[(y * w + x) * 4..(y * w + x) * 4 + 4];
                        let a = p[3] as u32;
                        acc[0] += p[0] as u32 * a;
                        acc[1] += p[1] as u32 * a;
                        acc[2] += p[2] as u32 * a;
                        acc[3] += a;
                        n += 1;
                    }
                }
                let o = &mut out[(ty * tw + tx) * 4..(ty * tw + tx) * 4 + 4];
                if acc[3] > 0 {
                    o[0] = (acc[0] / acc[3]) as u8;
                    o[1] = (acc[1] / acc[3]) as u8;
                    o[2] = (acc[2] / acc[3]) as u8;
                }
                o[3] = (acc[3] / n.max(1)) as u8;
            }
        }
        out
    };
    let bytes = glib::Bytes::from_owned(data);
    let tex = gdk::MemoryTexture::new(tw as i32, th as i32, gdk::MemoryFormat::R8g8b8a8, &bytes, tw * 4);
    let hx = ((shape.hot_x as f64 * f).round() as i32).clamp(0, tw as i32 - 1);
    let hy = ((shape.hot_y as f64 * f).round() as i32).clamp(0, th as i32 - 1);
    Some(gdk::Cursor::from_texture(&tex, hx, hy, None))
}

/// A window size that fits this screen: 1280 × 800, or less on a small one.
fn default_size(window: &adw::ApplicationWindow) -> (i32, i32) {
    let monitor = gdk::Display::default().and_then(|d| {
        let list = d.monitors();
        list.item(0).and_downcast::<gdk::Monitor>()
    });
    let _ = window;
    match monitor {
        Some(m) => {
            let g = m.geometry();
            (1280.min(g.width() * 85 / 100), 800.min(g.height() * 85 / 100))
        }
        None => (1280, 800),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(c) = self.client.take() {
            c.send(client::Cmd::Disconnect);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn errors_have_words() {
        for code in ["offline", "timeout", "busy", "wrong_password", "pairing_disabled", "host_key_mismatch", "lost"] {
            assert!(!super::error_title(code).is_empty());
            assert!(!super::error_detail(code, None).is_empty());
        }
        assert_eq!(super::error_detail("closed", Some("Disconnected from the computer")), "Disconnected from the computer");
    }
}

// Silence unused warnings for items only test runs read.
#[allow(dead_code)]
fn _unused(_: ClipboardMode) {}
