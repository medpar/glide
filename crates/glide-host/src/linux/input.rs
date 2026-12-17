//! Keyboard and pointer through GNOME's remote desktop session, on a thread
//! of their own so a slow encode never delays a keystroke. Pointer moves
//! that queue up are merged into the last one.

use super::mutter::Session;
use glide_core::keys::set1_to_evdev;
use glide_core::{InputEvent, MouseButton};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use tracing::{debug, warn};

/// A screen that takes input: its session, its stream and its size.
#[derive(Clone)]
pub struct Target {
    pub session: Arc<Session>,
    pub stream: String,
    pub w: u32,
    pub h: u32,
}

pub enum InputCmd {
    Event(InputEvent),
    /// An event on an extra display.
    On(Target, InputEvent),
    /// The main screen (None while there is none).
    Main(Option<Target>),
    Stop,
}

pub fn spawn() -> Sender<InputCmd> {
    let (tx, rx) = channel();
    let spawned = std::thread::Builder::new().name("input".into()).spawn(move || run(rx));
    if let Err(e) = spawned {
        warn!("input thread: {e}");
    }
    tx
}

fn run(rx: Receiver<InputCmd>) {
    let mut inj = Injector::default();
    let mut pending: Option<InputCmd> = None;
    loop {
        let cmd = match pending.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };
        if let InputCmd::Event(InputEvent::MouseMove { .. }) = &cmd {
            let mut latest = cmd;
            while let Ok(next) = rx.try_recv() {
                if matches!(next, InputCmd::Event(InputEvent::MouseMove { .. })) {
                    latest = next;
                } else {
                    pending = Some(next);
                    break;
                }
            }
            if let InputCmd::Event(e) = latest {
                inj.handle(e);
            }
            continue;
        }
        match cmd {
            InputCmd::Event(e) => inj.handle(e),
            InputCmd::On(t, e) => {
                let main = inj.target.replace(t);
                inj.handle(e);
                inj.target = main;
            }
            InputCmd::Main(t) => {
                let same = match (&inj.target, &t) {
                    (Some(a), Some(b)) => Arc::ptr_eq(&a.session, &b.session),
                    _ => false,
                };
                if !same {
                    // A new session starts with nothing held.
                    inj.keys.clear();
                    inj.buttons.clear();
                }
                inj.target = t;
            }
            InputCmd::Stop => {
                inj.release_all();
                break;
            }
        }
    }
}

const KEY_CAPSLOCK: u32 = 58;
const KEY_NUMLOCK: u32 = 69;

#[derive(Default)]
struct Injector {
    target: Option<Target>,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<i32>,
    warned_text: bool,
}

impl Injector {
    fn move_to(&self, t: &Target, x: u16, y: u16) {
        let px = (x as f64 + 0.5) * t.w as f64 / 65536.0;
        let py = (y as f64 + 0.5) * t.h as f64 / 65536.0;
        t.session.pointer_to(&t.stream, px, py);
    }

    fn handle(&mut self, e: InputEvent) {
        let Some(t) = self.target.clone() else { return };
        let s = &t.session;
        match e {
            InputEvent::MouseMove { x, y, .. } => self.move_to(&t, x, y),
            InputEvent::MouseButton { button, down, x, y } => {
                self.move_to(&t, x, y);
                let code = evdev_button(button);
                if down {
                    self.buttons.insert(code);
                } else if !self.buttons.remove(&code) {
                    debug!("button {code} released without a press");
                }
                s.button(code, down);
            }
            InputEvent::Wheel { dx, dy } => scroll(s, dx as i32, dy as i32),
            InputEvent::Key { scancode, down } => {
                let Some(code) = set1_to_evdev(scancode) else { return };
                let code = code as u32;
                if down {
                    self.keys.insert(code);
                } else {
                    self.keys.remove(&code);
                }
                s.key(code, down);
            }
            InputEvent::Text { text } => {
                for c in text.chars() {
                    let Some(sym) = keysym(c) else { continue };
                    s.keysym(sym, true);
                    s.keysym(sym, false);
                }
                if !self.warned_text && text.chars().any(|c| !c.is_ascii()) {
                    // GNOME types only what the PC's keyboard layout has.
                    self.warned_text = true;
                    debug!("typing text outside ASCII; characters missing from the layout are skipped");
                }
            }
            InputEvent::ReleaseAll => self.release_all(),
            InputEvent::LockKeys { caps, num } => {
                if let Some((now_caps, now_num)) = s.lock_keys() {
                    if now_caps != caps {
                        s.key(KEY_CAPSLOCK, true);
                        s.key(KEY_CAPSLOCK, false);
                    }
                    if now_num != num {
                        s.key(KEY_NUMLOCK, true);
                        s.key(KEY_NUMLOCK, false);
                    }
                }
            }
        }
    }

    fn release_all(&mut self) {
        let Some(t) = &self.target else {
            self.keys.clear();
            self.buttons.clear();
            return;
        };
        for k in std::mem::take(&mut self.keys) {
            t.session.key(k, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            t.session.button(b, false);
        }
    }
}

fn evdev_button(b: MouseButton) -> i32 {
    match b {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x113,
        MouseButton::Forward => 0x114,
    }
}

/// Mutter's axis flags: the scroll comes from something continuous (a
/// trackpad's scrolling, already with its momentum).
const AXIS_CONTINUOUS: u32 = 1 << 3;

/// Windows wheel units (120 a notch, +y up, +x right) into GNOME's: whole
/// notches as wheel steps, anything finer as smooth scrolling (10 a step).
fn scroll(s: &Session, dx: i32, dy: i32) {
    for step in scroll_plan(dx, dy) {
        match step {
            Scroll::Steps { axis, n } => s.scroll_steps(axis, n),
            Scroll::Smooth { dx, dy } => s.scroll(dx, dy, AXIS_CONTINUOUS),
        }
    }
}

#[derive(Debug, PartialEq)]
enum Scroll {
    Steps { axis: u32, n: i32 },
    Smooth { dx: f64, dy: f64 },
}

fn scroll_plan(dx: i32, dy: i32) -> Vec<Scroll> {
    if dx == 0 && dy == 0 {
        return Vec::new();
    }
    if dx % 120 == 0 && dy % 120 == 0 {
        let mut v = Vec::new();
        if dy != 0 {
            v.push(Scroll::Steps { axis: 0, n: -dy / 120 });
        }
        if dx != 0 {
            v.push(Scroll::Steps { axis: 1, n: dx / 120 });
        }
        return v;
    }
    vec![Scroll::Smooth { dx: dx as f64 * 10.0 / 120.0, dy: -dy as f64 * 10.0 / 120.0 }]
}

/// The X keysym that types `c`.
fn keysym(c: char) -> Option<u32> {
    let cp = c as u32;
    Some(match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        c if c.is_control() => return None,
        _ if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) => cp,
        _ => 0x0100_0000 | cp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_notches_are_steps_and_the_rest_is_smooth() {
        assert_eq!(scroll_plan(0, 120), vec![Scroll::Steps { axis: 0, n: -1 }]);
        assert_eq!(scroll_plan(0, -240), vec![Scroll::Steps { axis: 0, n: 2 }]);
        assert_eq!(scroll_plan(120, 0), vec![Scroll::Steps { axis: 1, n: 1 }]);
        assert_eq!(scroll_plan(0, 6), vec![Scroll::Smooth { dx: 0.0, dy: -0.5 }]);
        assert!(scroll_plan(0, 0).is_empty());
    }

    #[test]
    fn keysyms() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('€'), Some(0x0100_20ac));
        assert_eq!(keysym('\n'), Some(0xff0d));
        assert_eq!(keysym('\u{1}'), None);
    }
}
