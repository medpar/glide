//! The application: its state, actions, style and the network runtime.

use crate::session::video;
use crate::store::Store;
use crate::{home, http, prefs, testmode, update};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;

pub const APP_ID: &str = "io.github.medpar.Glide";

pub struct App {
    pub adw: adw::Application,
    pub store: RefCell<Store>,
    pub video_caps: video::Caps,
    pub home: RefCell<Option<Rc<home::Home>>>,
    /// Which PCs the relay sees online, by 9-digit ID.
    pub online: RefCell<HashMap<String, bool>>,
    pub test: Option<testmode::Config>,
}

thread_local! {
    static APP: OnceCell<Rc<App>> = const { OnceCell::new() };
}

/// The application's state (main thread only).
pub fn get() -> Rc<App> {
    APP.with(|a| a.get().expect("the app has started").clone())
}

/// The runtime the connections run on.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .thread_name("glide-net")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

const CSS: &str = r#"
.glide-video { background-color: black; }
.glide-scrim { background-color: alpha(black, 0.6); color: white; }
.glide-transfer { border-radius: 12px; padding: 6px 8px 6px 14px; }
.pc-tile { border-radius: 10px; background-color: black; }
.pc-tile-placeholder { background-image: linear-gradient(to bottom, #7389b5, #334270); }
.pc-tile-placeholder image { color: alpha(white, 0.55); }
.pc-tile-shade { background-image: linear-gradient(to bottom, transparent 45%, alpha(black, 0.6)); }
.pc-tile-name { color: white; font-weight: 600; text-shadow: 0 1px 2px alpha(black, 0.3); }
.pc-tile-status { color: alpha(white, 0.85); font-size: 0.85em; text-shadow: 0 1px 2px alpha(black, 0.3); }
.pc-dot { min-width: 6px; min-height: 6px; border-radius: 3px; background-color: @success_color; }
.pc-dot.connected { background-color: @accent_bg_color; }
.pc-tile-more { min-width: 26px; min-height: 26px; padding: 0; border-radius: 13px; color: white; background-color: alpha(black, 0.35); }
.pc-tile-more:hover { background-color: alpha(black, 0.5); }
flowboxchild.pc-tile-child { padding: 0; border-radius: 12px; }
flowboxchild.pc-tile-child:focus-visible { outline: 3px solid alpha(@accent_color, 0.5); outline-offset: 1px; }
.section-title { font-weight: 600; }
"#;

pub fn run() -> std::process::ExitCode {
    let test = testmode::Config::from_env();
    let mut flags = gio::ApplicationFlags::empty();
    if test.is_some() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let application = adw::Application::builder().application_id(APP_ID).flags(flags).build();
    let test_cfg = test.clone();
    application.connect_startup(move |a| startup(a, test_cfg.clone()));
    application.connect_activate(|_| activate());
    let code = application.run_with_args::<&str>(&[]);
    std::process::ExitCode::from(code.get().clamp(0, 255) as u8)
}

fn startup(application: &adw::Application, test: Option<testmode::Config>) {
    let gst_ok = match gst::init() {
        Ok(()) => true,
        Err(e) => {
            eprintln!("glide: GStreamer: {e}");
            false
        }
    };
    let display = gdk::Display::default().expect("a display");
    let caps = video::Caps::probe(&display, gst_ok);
    eprintln!("glide: video: {}", caps.describe());

    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    gtk::Window::set_default_icon_name(APP_ID);

    let store = match &test {
        Some(t) => Store::ephemeral(t.pcs()),
        None => Store::load(),
    };
    let app = Rc::new(App {
        adw: application.clone(),
        store: RefCell::new(store),
        video_caps: caps,
        home: RefCell::new(None),
        online: RefCell::new(HashMap::new()),
        test,
    });
    APP.with(|a| {
        let _ = a.set(app.clone());
    });

    let action = |name: &str, accels: &[&str], f: fn()| {
        let a = gio::SimpleAction::new(name, None);
        a.connect_activate(move |_, _| f());
        application.add_action(&a);
        if !accels.is_empty() {
            application.set_accels_for_action(&format!("app.{name}"), accels);
        }
    };
    action("preferences", &[], || {
        prefs::show(None);
    });
    action("sharing", &[], || {
        prefs::show(Some("sharing"));
    });
    action("about", &[], show_about);
    action("add-pc", &[], || {
        crate::editor::add();
    });
    action("quit", &[], || get().adw.quit());
    set_shortcuts(true);

    if app.test.is_none() {
        update::at_launch();
    }
    // Which PCs are online, every 20 seconds.
    poll_online();
    glib::timeout_add_seconds_local(20, || {
        poll_online();
        glib::ControlFlow::Continue
    });
}

/// The app's keyboard shortcuts. They're off while a session has the
/// keyboard, so Ctrl+W, Ctrl+Q and the rest reach the PC.
const SHORTCUTS: &[(&str, &[&str])] = &[
    ("app.preferences", &["<Control>comma"]),
    ("app.add-pc", &["<Control>n"]),
    ("app.quit", &["<Control>q"]),
    ("window.close", &["<Control>w"]),
    ("win.search", &["<Control>f"]),
    ("session.fullscreen", &["F11"]),
];

pub fn set_shortcuts(on: bool) {
    let app = get();
    for (action, accels) in SHORTCUTS {
        app.adw.set_accels_for_action(action, if on { accels } else { &[] });
    }
}

fn activate() {
    let app = get();
    if let Some(home) = app.home.borrow().as_ref() {
        home.window.present();
        return;
    }
    let home = home::Home::new(&app.adw);
    app.home.replace(Some(home.clone()));
    home.window.present();
    if let Some(t) = app.test.clone() {
        testmode::start(t);
    }
}

fn show_about() {
    let app = get();
    let about = adw::AboutDialog::builder()
        .application_name("Glide")
        .application_icon(APP_ID)
        .version(glide_core::VERSION)
        .comments("Remote desktop to your PC, even where RDP can't get through.")
        .website("https://github.com/medpar/glide")
        .issue_url("https://github.com/medpar/glide/issues")
        .build();
    let parent = app.adw.active_window();
    about.present(parent.as_ref());
}

/// Asks the relay which saved PCs are online.
pub fn poll_online() {
    let app = get();
    let relay = app.store.borrow().settings.relay_or_default();
    let mut ids: Vec<String> = app.store.borrow().pcs.iter().map(|p| p.host_id.clone()).collect();
    ids.sort();
    ids.dedup();
    if relay.contains("relay.invalid") {
        return;
    }
    for id in ids {
        let url = format!("{relay}/v1/h/{id}/status");
        glib::spawn_future_local(async move {
            let online = match http::get(&url, 64 * 1024).await {
                Ok((200, body)) => serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("online").and_then(|o| o.as_bool())),
                Ok((404, _)) => Some(false),
                _ => None,
            };
            let app = get();
            let changed = match online {
                Some(o) => app.online.borrow_mut().insert(id.clone(), o) != Some(o),
                None => app.online.borrow_mut().remove(&id).is_some(),
            };
            if changed {
                if let Some(home) = app.home.borrow().as_ref() {
                    home.refresh_status();
                }
            }
        });
    }
}
