//! Test runs on CI runners, set up with environment variables. They keep
//! nothing on disk, take screenshots from inside the app, drive a session
//! with a synthetic host and print one `TEST` line of measurements.
//!
//! - `GLIDE_TEST_SHOTS=DIR`: screenshots of the windows, as PNG;
//! - `GLIDE_TEST_CONNECT=ID`: a session with that (synthetic) host;
//! - `GLIDE_TEST_PASSWORD=PW`: its password (only for throwaway hosts);
//! - `GLIDE_TEST_SECONDS=N`: how long to measure the session (10);
//! - `GLIDE_TEST_PROBES=N`: clicks timed from input to picture (10).

use crate::app;
use crate::session::{Session, video};
use crate::store::{self, Pc};
use adw::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    pub shots: Option<PathBuf>,
    pub connect: Option<String>,
    pub password: Option<String>,
    pub seconds: u64,
    pub probes: u32,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

impl Config {
    pub fn from_env() -> Option<Config> {
        let shots = env("GLIDE_TEST_SHOTS").map(PathBuf::from);
        let connect = env("GLIDE_TEST_CONNECT").map(|c| store::digits(&c));
        if shots.is_none() && connect.is_none() {
            return None;
        }
        // A new identity each run: nothing is read from or written to ~/.config.
        store::set_identity_override(glide_core::crypto::b64(&glide_core::crypto::Identity::generate().to_bytes()));
        Some(Config {
            shots,
            connect,
            password: env("GLIDE_TEST_PASSWORD"),
            seconds: env("GLIDE_TEST_SECONDS").and_then(|s| s.parse().ok()).unwrap_or(10),
            probes: env("GLIDE_TEST_PROBES").and_then(|s| s.parse().ok()).unwrap_or(10),
        })
    }

    /// The PCs the window shows: the test host and two made-up ones.
    pub fn pcs(&self) -> Vec<Pc> {
        let mut list = Vec::new();
        if let Some(id) = &self.connect {
            let mut pc = Pc::new(id);
            pc.favorite = true;
            list.push(pc);
        }
        let mut office = Pc::new("482913576");
        office.friendly_name = "Office PC".into();
        office.last_connected = Some(store::now_unix() - 2 * 86_400 - 600);
        list.push(office);
        let mut studio = Pc::new("731205948");
        studio.friendly_name = "Studio".into();
        list.push(studio);
        list
    }
}

/// Renders a widget (a whole window, with its dialogs) to a PNG. GTK drops a
/// widget's render node whenever it's queued for drawing (every video
/// frame), so the node is taken right after a paint and rendered afterwards.
pub async fn shot(widget: &impl IsA<gtk::Widget>, name: &str) {
    let widget: gtk::Widget = widget.as_ref().clone();
    let (tx, rx) = async_channel::bounded::<Option<gsk::RenderNode>>(1);
    let pending: Rc<RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>> = Rc::default();
    if let Some(clock) = widget.frame_clock() {
        let (w, tx, slot) = (widget.clone(), tx.clone(), pending.clone());
        let id = clock.connect_after_paint(move |_| {
            if let Some((clock, id)) = slot.take() {
                clock.disconnect(id);
                let _ = tx.try_send(node_of(&w));
            }
        });
        pending.replace(Some((clock, id)));
        widget.queue_draw();
    }
    // No paint within 2 s (nothing on screen): take what there is.
    let fired = Rc::new(Cell::new(false));
    let f = fired.clone();
    let source = glib::timeout_add_local_once(Duration::from_secs(2), move || {
        f.set(true);
        let _ = tx.try_send(None);
    });
    let node = match rx.recv().await {
        Ok(Some(node)) => {
            if !fired.get() {
                source.remove();
            }
            Some(node)
        }
        _ => {
            if let Some((clock, id)) = pending.take() {
                clock.disconnect(id);
            }
            node_of(&widget)
        }
    };
    let Some(node) = node else {
        println!("TEST shot {name}: empty");
        return;
    };
    render(&widget, &node, name);
}

/// The widget as it was last drawn.
fn node_of(widget: &gtk::Widget) -> Option<gsk::RenderNode> {
    let (w, h) = (widget.width(), widget.height());
    if w <= 0 || h <= 0 {
        return None;
    }
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, w as f64, h as f64);
    snapshot.to_node()
}

fn render(widget: &gtk::Widget, node: &gsk::RenderNode, name: &str) {
    let Some(dir) = app::get().test.as_ref().and_then(|t| t.shots.clone()) else { return };
    let _ = std::fs::create_dir_all(&dir);
    let Some(renderer) = widget.native().and_then(|n| n.renderer()) else { return };
    let (w, h) = (widget.width(), widget.height());
    let scale = crate::session::view::surface_scale(widget);
    let snapshot = gtk::Snapshot::new();
    snapshot.scale(scale as f32, scale as f32);
    snapshot.append_node(node);
    let Some(node) = snapshot.to_node() else { return };
    let rect = graphene::Rect::new(0.0, 0.0, (w as f64 * scale) as f32, (h as f64 * scale) as f32);
    let texture = renderer.render_texture(&node, Some(&rect));
    let path = dir.join(format!("{name}.png"));
    match texture.save_to_png(&path) {
        Ok(()) => println!("TEST shot {name}: {}x{}", texture.width(), texture.height()),
        Err(e) => println!("TEST shot {name}: {e}"),
    }
}

async fn sleep(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

fn finish(ok: bool, why: &str) -> ! {
    println!("TEST result {}{}", if ok { "OK" } else { "FAILED" }, if why.is_empty() { String::new() } else { format!(" ({why})") });
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(if ok { 0 } else { 1 })
}

/// The scripted run, from the main window on.
pub fn start(cfg: Config) {
    let deadline = cfg.seconds + 90;
    glib::timeout_add_seconds_local_once(deadline as u32, move || {
        for s in crate::session::all() {
            println!("{}", s.report());
        }
        finish(false, "timed out");
    });
    glib::spawn_future_local(async move {
        let app = app::get();
        let Some(home) = app.home.borrow().clone() else { return };
        // Let the relay answer which PCs are online.
        sleep(2500).await;
        shot(&home.window, "01-devices").await;

        if let Some(d) = crate::editor::add() {
            sleep(900).await;
            shot(&home.window, "02-add-pc").await;
            d.close();
        }
        sleep(400).await;
        if let Some(d) = crate::prefs::show(Some("sharing")) {
            sleep(4500).await;
            shot(&home.window, "03-preferences-sharing").await;
            d.set_visible_page_name("general");
            sleep(600).await;
            shot(&home.window, "04-preferences-general").await;
            d.set_visible_page_name("advanced");
            sleep(600).await;
            shot(&home.window, "05-preferences-advanced").await;
            d.close();
        }
        sleep(400).await;
        let Some(host) = cfg.connect.clone() else { finish(true, "") };
        let id = app.store.borrow().find_by_host(&host).map(|p| p.id.clone());
        match id.and_then(|id| crate::session::open(&id)) {
            Some(_) => {}
            None => finish(false, "no session"),
        }
    });
}

pub fn session_test() -> Option<SessionTest> {
    let cfg = app::get().test.clone()?;
    cfg.connect.as_ref()?;
    Some(SessionTest { cfg, probe: Rc::new(Probe::default()) })
}

#[derive(Default)]
struct Probe {
    /// Where the click goes, 0…1 of the PC's screen.
    at: Cell<(f64, f64)>,
    /// When the button went down (glib monotonic µs); 0 when not probing.
    sent_us: Cell<i64>,
    /// Input to decoded picture, and to the frame drawn, in ms.
    decoded_ms: RefCell<Vec<f64>>,
    shown_ms: RefCell<Vec<f64>>,
    /// The press whose picture is waiting to be drawn.
    drawn_for: Cell<i64>,
}

pub struct SessionTest {
    cfg: Config,
    probe: Rc<Probe>,
}

/// BGRx pixel at (x, y), 0…1, of a decoded picture in memory.
fn pixel(picture: &video::Picture, x: f64, y: f64) -> Option<(u8, u8, u8)> {
    match picture {
        video::Picture::Bgrx { data, width, height, stride } => {
            let (px, py) = ((x * *width as f64) as usize, (y * *height as f64) as usize);
            let i = py * *stride as usize + px * 4;
            let p = data.get(i..i + 3)?;
            Some((p[2], p[1], p[0]))
        }
        video::Picture::Sample { sample, dmabuf: false } => {
            let caps = sample.caps()?;
            let info = gst_video::VideoInfo::from_caps(caps).ok()?;
            let buffer = sample.buffer()?;
            let map = buffer.map_readable().ok()?;
            let (px, py) = ((x * info.width() as f64) as usize, (y * info.height() as f64) as usize);
            let stride = info.stride()[0] as usize;
            let i = info.offset()[0] + py * stride + px * 4;
            let p = map.get(i..i + 3)?;
            Some((p[2], p[1], p[0]))
        }
        _ => None,
    }
}

impl SessionTest {
    pub fn password(&self) -> Option<String> {
        self.cfg.password.clone()
    }

    /// Every decoded frame, before it's drawn: has the click shown up?
    pub fn on_frame(&self, frame: &video::Frame) {
        let sent = self.probe.sent_us.get();
        if sent == 0 {
            return;
        }
        let (x, y) = self.probe.at.get();
        // The synthetic PC draws a pink square under a pressed button, white otherwise.
        if let Some((r, g, b)) = pixel(&frame.picture, x, y) {
            let (r, g, b) = (r as i32, g as i32, b as i32);
            if r > 200 && r - g > 25 && r - b > 40 {
                self.probe.decoded_ms.borrow_mut().push((frame.decoded_us - sent) as f64 / 1000.0);
                self.probe.sent_us.set(0);
                self.probe.drawn_for.set(sent);
            }
        }
    }

    /// The frame on screen now (after `on_frame` found the click).
    pub fn on_drawn(&self, drawn_us: i64) {
        let sent = self.probe.drawn_for.replace(0);
        if sent != 0 {
            self.probe.shown_ms.borrow_mut().push((drawn_us - sent) as f64 / 1000.0);
        }
    }

    pub fn first_frame(&self, s: &Rc<Session>) {
        let weak = Rc::downgrade(s);
        let cfg = self.cfg.clone();
        let probe = self.probe.clone();
        glib::spawn_future_local(async move {
            sleep(1500).await;
            let Some(s) = weak.upgrade() else { return };
            // Typing: evdev codes + 8, as GTK reports them (G L I D E, space, 1 2 3).
            for code in [34u32, 38, 23, 32, 18, 57, 2, 3, 4] {
                s.send_key(code + 8, true);
                s.send_key(code + 8, false);
            }
            // The clipboard both ways: the synthetic PC answers "remote: …".
            s.clipboard_sync().send_text("hello from linux");
            // Wheel and a move.
            s.scroll_by(0.0, 1.0);
            s.move_to(0.25, 0.75);
            drop(s);
            sleep(1200).await;

            // Input to picture: press, wait for the pink square, release.
            let mut fails = 0;
            for i in 0..cfg.probes {
                let Some(s) = weak.upgrade() else { return };
                let at = (0.3 + 0.04 * (i % 10) as f64, 0.6);
                probe.at.set(at);
                s.move_to(at.0, at.1);
                drop(s);
                sleep(250).await;
                let Some(s) = weak.upgrade() else { return };
                let sent = glib::monotonic_time();
                probe.sent_us.set(sent);
                s.press(at.0, at.1, true);
                let mut waited = 0;
                while probe.sent_us.get() != 0 && waited < 2000 {
                    sleep(5).await;
                    waited += 5;
                }
                if probe.sent_us.replace(0) != 0 {
                    fails += 1;
                }
                s.press(at.0, at.1, false);
                drop(s);
                sleep(300).await;
            }

            let Some(s) = weak.upgrade() else { return };
            // What the PC sent back, and what reached this computer's clipboard
            // (only while the window is in front, which needs a seat).
            let clip = s.clipboard_sync().remote_text().unwrap_or_default();
            let local = s.clipboard_sync().local_text().await.unwrap_or_default();
            let active = s.window.is_active();
            let seat = gdk::Display::default().and_then(|d| d.default_seat()).is_some();
            shot(&s.window, "06-session").await;
            // Connection Information, then back to the picture.
            s.show_info();
            drop(s);
            sleep(1500).await;
            let Some(s) = weak.upgrade() else { return };
            shot(&s.window, "07-connection-info").await;
            if let Some(d) = s.window.visible_dialog() {
                d.close();
            }
            drop(s);
            // The rest of the measuring time, then full screen on the PC's second screen (1920 × 1080).
            sleep(cfg.seconds.saturating_sub(6) * 1000).await;
            let Some(s) = weak.upgrade() else { return };
            s.window.fullscreen();
            s.select_display(1);
            drop(s);
            sleep(3500).await;
            let Some(s) = weak.upgrade() else { return };
            shot(&s.window, "08-session-fullscreen").await;

            let stat = |v: &[f64]| {
                let mut v = v.to_vec();
                v.sort_by(|a, b| a.total_cmp(b));
                match v.len() {
                    0 => "-".to_string(),
                    n => format!("{:.1}/{:.1}/{:.1}", v[0], v[n / 2], v[n - 1]),
                }
            };
            println!("{}", s.report());
            println!(
                "TEST probe input_to_decoded_ms(min/median/max)={} input_to_drawn_ms={} probes={} missed={} clipboard_from_pc={:?} local_clipboard={:?} window_active={} seat={}",
                stat(&probe.decoded_ms.borrow()),
                stat(&probe.shown_ms.borrow()),
                cfg.probes,
                fails,
                clip,
                local,
                active,
                seat
            );
            let ok_clip = clip == "remote: hello from linux" && (!active || local == clip);
            let ok_frames = s.is_connected();
            let ok_probe = cfg.probes == 0 || !probe.decoded_ms.borrow().is_empty();
            s.window.close();
            sleep(500).await;
            match (ok_frames, ok_clip, ok_probe) {
                (true, true, true) => finish(true, ""),
                (false, _, _) => finish(false, "no picture"),
                (_, false, _) => finish(false, "clipboard"),
                _ => finish(false, "no click came back"),
            }
        });
    }
}
