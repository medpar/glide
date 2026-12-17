//! Keyboard and mouse: Quartz events posted where the hardware's come in
//! (the HID event tap), so apps can't tell them from a real keyboard and
//! mouse. Keys arrive as PC scancodes and press the same physical keys here
//! (glide_core::keys): this Mac's keyboard layout decides the character, and
//! the PC's Windows key is ⌘.

use glide_core::{InputEvent, MouseButton, keys};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType, CGMouseButton, CGScrollEventUnit};
use std::collections::HashSet;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

pub enum InputCmd {
    Event(InputEvent),
    /// The screen being shown moved or changed size.
    Rect(CGRect),
    Stop,
}

/// Input runs on its own thread at the highest priority so a slow encode
/// never delays a keystroke. Consecutive mouse moves collapse into the latest.
pub fn spawn(rect: CGRect) -> Sender<InputCmd> {
    let (tx, rx) = channel::<InputCmd>();
    let spawned = std::thread::Builder::new().name("input".into()).spawn(move || {
        // SAFETY: sets this thread's own scheduling class.
        unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
        let mut inj = Injector::new(rect);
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
                InputCmd::Rect(r) => inj.rect = r,
                InputCmd::Stop => break,
            }
        }
        inj.release_all();
    });
    if let Err(e) = spawned {
        tracing::warn!("input thread: {e}");
    }
    tx
}

const CAPS_LOCK: u16 = 0x3A;

struct Click {
    button: MouseButton,
    count: i64,
    at: Instant,
    pos: CGPoint,
}

struct Injector {
    source: Option<CFRetained<CGEventSource>>,
    /// The screen being shown, in points of the global desktop.
    rect: CGRect,
    iso: bool,
    /// Scancodes held down.
    keys: HashSet<u16>,
    buttons: Vec<MouseButton>,
    pos: CGPoint,
    last_move_seq: Option<u16>,
    click: Option<Click>,
    double_click: Duration,
    /// Scrolling not yet sent: less than a pixel.
    wheel: (f64, f64),
}

impl Injector {
    fn new(rect: CGRect) -> Injector {
        let (kind, iso) = super::sys::keyboard();
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
        if let Some(s) = &source {
            // The Mac's own keyboard type decides the layout's ISO/ANSI/JIS keys;
            // and the local mouse and keyboard stay live while remote events come in.
            CGEventSource::set_keyboard_type(Some(s), kind as u32);
            CGEventSource::set_local_events_suppression_interval(Some(s), 0.0);
        }
        let interval = objc2_app_kit::NSEvent::doubleClickInterval();
        Injector {
            source,
            rect,
            iso,
            keys: HashSet::new(),
            buttons: Vec::new(),
            pos: CGPoint { x: rect.origin.x + rect.size.width / 2.0, y: rect.origin.y + rect.size.height / 2.0 },
            last_move_seq: None,
            click: None,
            double_click: Duration::from_secs_f64(if interval > 0.0 { interval } else { 0.5 }),
            wheel: (0.0, 0.0),
        }
    }

    fn post(&self, e: &CGEvent) {
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(e));
    }

    /// 0…65535 across the screen being shown → a point on the desktop.
    fn point(&self, x: u16, y: u16) -> CGPoint {
        to_point(self.rect, x, y)
    }

    /// The modifier keys held down, as every event must carry them.
    fn flags(&self) -> CGEventFlags {
        let mut f = CGEventFlags::empty();
        for &sc in &self.keys {
            f |= match sc {
                0x2A | 0x36 => CGEventFlags::MaskShift,
                keys::LEFT_CTRL | keys::RIGHT_CTRL => CGEventFlags::MaskControl,
                0x38 | 0x138 => CGEventFlags::MaskAlternate,
                keys::LEFT_META | keys::RIGHT_META => CGEventFlags::MaskCommand,
                _ => CGEventFlags::empty(),
            };
        }
        f | (CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState) & CGEventFlags::MaskAlphaShift)
    }

    fn handle(&mut self, e: InputEvent) {
        match e {
            InputEvent::MouseMove { x, y, seq } => {
                // Drop stale out-of-order datagrams so the pointer never jumps back
                // (seq 0 is a probe's, which doesn't count).
                if seq != 0 {
                    if let Some(last) = self.last_move_seq
                        && (seq.wrapping_sub(last) as i16) < 0
                    {
                        return;
                    }
                    self.last_move_seq = Some(seq);
                }
                self.move_to(self.point(x, y));
            }
            InputEvent::MouseButton { button, down, x, y } => {
                let at = self.point(x, y);
                if at != self.pos {
                    self.move_to(at);
                }
                self.button(button, down);
            }
            InputEvent::Wheel { dx, dy } => self.scroll(dx, dy),
            InputEvent::Key { scancode, down } => self.key(scancode, down),
            InputEvent::Text { text } => self.text(&text),
            InputEvent::ReleaseAll => self.release_all(),
            InputEvent::LockKeys { caps, .. } => super::sys::set_caps_lock(caps),
        }
    }

    fn move_to(&mut self, p: CGPoint) {
        let (ty, button) = match self.buttons.first() {
            None => (CGEventType::MouseMoved, CGMouseButton::Left),
            Some(MouseButton::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
            Some(MouseButton::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
            Some(_) => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
        };
        let Some(ev) = CGEvent::new_mouse_event(self.source.as_deref(), ty, p, button) else { return };
        // Apps that follow relative motion (games, 3D) read the deltas.
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaX, (p.x - self.pos.x).round() as i64);
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaY, (p.y - self.pos.y).round() as i64);
        if let Some(b) = self.buttons.first().copied().filter(|b| !matches!(b, MouseButton::Left | MouseButton::Right)) {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventButtonNumber, number(b));
        }
        CGEvent::set_flags(Some(&ev), self.flags());
        self.post(&ev);
        self.pos = p;
    }

    fn button(&mut self, button: MouseButton, down: bool) {
        let held = self.buttons.contains(&button);
        if down == held {
            return;
        }
        if down {
            self.buttons.push(button);
        } else {
            self.buttons.retain(|b| *b != button);
        }
        // Double and triple clicks: the Mac counts them from the events' click state.
        let count = if down {
            let near = |c: &Click| c.button == button && c.at.elapsed() < self.double_click && (c.pos.x - self.pos.x).abs() < 5.0 && (c.pos.y - self.pos.y).abs() < 5.0;
            let count = self.click.as_ref().filter(|c| near(c)).map_or(1, |c| c.count + 1);
            self.click = Some(Click { button, count, at: Instant::now(), pos: self.pos });
            count
        } else {
            self.click.as_ref().filter(|c| c.button == button).map_or(1, |c| c.count)
        };
        let (ty, cg) = match (button, down) {
            (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
            (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };
        let Some(ev) = CGEvent::new_mouse_event(self.source.as_deref(), ty, self.pos, cg) else { return };
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventButtonNumber, number(button));
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventClickState, count);
        CGEvent::set_flags(Some(&ev), self.flags());
        self.post(&ev);
    }

    /// Windows wheel units (120 a notch, about 3 per point of trackpad travel)
    /// become pixels: smooth, as a trackpad scrolls.
    fn scroll(&mut self, dx: i16, dy: i16) {
        let Some((wheel1, wheel2)) = wheel_pixels(&mut self.wheel, dx, dy) else { return };
        let Some(ev) = CGEvent::new_scroll_wheel_event2(self.source.as_deref(), CGScrollEventUnit::Pixel, 2, wheel1, wheel2, 0) else { return };
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::ScrollWheelEventIsContinuous, 1);
        CGEvent::set_flags(Some(&ev), self.flags());
        self.post(&ev);
    }

    fn key(&mut self, scancode: u16, down: bool) {
        if scancode == CAPS_LOCK {
            // The lock lives in the keyboard driver; a key event can't toggle it.
            if down {
                let on = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState).contains(CGEventFlags::MaskAlphaShift);
                super::sys::set_caps_lock(!on);
            }
            return;
        }
        let Some(vk) = keys::set1_to_mac(scancode, self.iso) else { return };
        let repeat = down && self.keys.contains(&scancode);
        if down {
            self.keys.insert(scancode);
        } else {
            self.keys.remove(&scancode);
        }
        let Some(ev) = CGEvent::new_keyboard_event(self.source.as_deref(), vk, down) else { return };
        if repeat {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::KeyboardEventAutorepeat, 1);
        }
        CGEvent::set_flags(Some(&ev), self.flags() | key_flags(vk));
        self.post(&ev);
    }

    /// Unicode text, whatever this Mac's keyboard layout: up to 20 UTF-16
    /// units per event (the most one carries), never splitting a character.
    fn text(&mut self, text: &str) {
        let mut chunk: Vec<u16> = Vec::with_capacity(20);
        let mut buf = [0u16; 2];
        for c in text.chars() {
            let units = c.encode_utf16(&mut buf);
            if chunk.len() + units.len() > 20 {
                self.type_units(&chunk);
                chunk.clear();
            }
            chunk.extend_from_slice(units);
        }
        self.type_units(&chunk);
    }

    fn type_units(&self, units: &[u16]) {
        if units.is_empty() {
            return;
        }
        for down in [true, false] {
            let Some(ev) = CGEvent::new_keyboard_event(self.source.as_deref(), 0, down) else { return };
            // SAFETY: `units` holds `units.len()` UTF-16 units.
            unsafe { CGEvent::keyboard_set_unicode_string(Some(&ev), units.len() as _, units.as_ptr()) };
            CGEvent::set_flags(Some(&ev), CGEventFlags::empty());
            self.post(&ev);
        }
    }

    fn release_all(&mut self) {
        self.last_move_seq = None;
        self.wheel = (0.0, 0.0);
        let held: Vec<u16> = self.keys.iter().copied().collect();
        for sc in held {
            self.key(sc, false);
        }
        for b in self.buttons.clone() {
            self.button(b, false);
        }
    }
}

/// 0…65535 across `rect` → a point on the desktop.
fn to_point(rect: CGRect, x: u16, y: u16) -> CGPoint {
    CGPoint { x: rect.origin.x + x as f64 * rect.size.width / 65536.0, y: rect.origin.y + y as f64 * rect.size.height / 65536.0 }
}

/// Windows wheel units to whole pixels for Quartz's two wheel axes, keeping
/// what's left over for the next event. +y scrolls up on both; Quartz's
/// horizontal axis runs the other way.
fn wheel_pixels(rest: &mut (f64, f64), dx: i16, dy: i16) -> Option<(i32, i32)> {
    rest.0 += dx as f64 / 3.0;
    rest.1 += dy as f64 / 3.0;
    let (px, py) = (rest.0.trunc(), rest.1.trunc());
    if px == 0.0 && py == 0.0 {
        return None;
    }
    rest.0 -= px;
    rest.1 -= py;
    Some((py as i32, -px as i32))
}

fn number(b: MouseButton) -> i64 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

/// Flags a real keyboard adds for some keys: arrows and the keypad are
/// "numeric pad" keys; arrows, function and navigation keys are "fn" keys.
fn key_flags(vk: u16) -> CGEventFlags {
    match vk {
        0x7B..=0x7E => CGEventFlags::MaskNumericPad | CGEventFlags::MaskSecondaryFn,
        0x41 | 0x43 | 0x45 | 0x47 | 0x4B | 0x4C | 0x4E | 0x51..=0x59 | 0x5B | 0x5C => CGEventFlags::MaskNumericPad,
        0x60..=0x65 | 0x67 | 0x69..=0x6F | 0x71..=0x7A => CGEventFlags::MaskSecondaryFn,
        _ => CGEventFlags::empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CGSize;

    #[test]
    fn pointer_spans_the_screen() {
        // A second screen to the left of the main one, in points.
        let rect = CGRect { origin: CGPoint { x: -1440.0, y: 0.0 }, size: CGSize { width: 1440.0, height: 900.0 } };
        assert_eq!(to_point(rect, 0, 0), CGPoint { x: -1440.0, y: 0.0 });
        let p = to_point(rect, 32768, 65535);
        assert_eq!((p.x, p.y.round()), (-720.0, 900.0));
    }

    #[test]
    fn wheel_notches_and_trackpad_steps() {
        let mut rest = (0.0, 0.0);
        // A Windows notch (120) is 40 pixels; up stays up, right is Quartz's minus.
        assert_eq!(wheel_pixels(&mut rest, 0, 120), Some((40, 0)));
        assert_eq!(wheel_pixels(&mut rest, 120, 0), Some((0, -40)));
        // A trackpad's single point (3 units) is one pixel; smaller steps add up.
        assert_eq!(wheel_pixels(&mut rest, 0, -3), Some((-1, 0)));
        assert_eq!(wheel_pixels(&mut rest, 0, 2), None);
        assert_eq!(wheel_pixels(&mut rest, 0, 2), Some((1, 0)));
        assert!(rest.1.abs() < 0.5);
    }

    #[test]
    fn arrows_and_function_keys_carry_their_flags() {
        assert!(key_flags(0x7E).contains(CGEventFlags::MaskNumericPad | CGEventFlags::MaskSecondaryFn));
        assert_eq!(key_flags(0x52), CGEventFlags::MaskNumericPad);
        assert_eq!(key_flags(0x7A), CGEventFlags::MaskSecondaryFn);
        assert_eq!(key_flags(0x00), CGEventFlags::empty());
    }
}
