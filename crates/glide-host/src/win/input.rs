//! Keyboard and mouse injection with SendInput (scancodes, so the PC's own
//! keyboard layout applies, exactly like a physical keyboard).

use glide_core::{InputEvent, MouseButton};
use std::collections::HashSet;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Injector {
    rect: RECT,
    keys: HashSet<u16>,
    buttons: HashSet<u8>,
    last_move_seq: Option<u16>,
}

impl Injector {
    pub fn new(rect: RECT) -> Injector {
        Injector { rect, keys: HashSet::new(), buttons: HashSet::new(), last_move_seq: None }
    }

    pub fn set_rect(&mut self, rect: RECT) {
        self.rect = rect;
    }

    pub fn rect(&self) -> RECT {
        self.rect
    }

    fn abs(&self, x: u16, y: u16) -> (i32, i32) {
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
            )
        };
        let r = self.rect;
        let w = (r.right - r.left).max(1) as i64;
        let h = (r.bottom - r.top).max(1) as i64;
        let px = r.left as i64 + (x as i64 * w) / 65536;
        let py = r.top as i64 + (y as i64 * h) / 65536;
        let nx = ((px - vx as i64) * 65535 + (vw as i64 - 1) / 2) / (vw as i64 - 1);
        let ny = ((py - vy as i64) * 65535 + (vh as i64 - 1) / 2) / (vh as i64 - 1);
        (nx.clamp(0, 65535) as i32, ny.clamp(0, 65535) as i32)
    }

    fn mouse(&self, x: u16, y: u16, flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
        let (dx, dy) = self.abs(x, y);
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn wheel(data: i32, horizontal: bool) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data as u32,
                    dwFlags: if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn key(scancode: u16, down: bool) -> INPUT {
        let mut flags = KEYEVENTF_SCANCODE;
        if scancode & 0x100 != 0 {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: scancode & 0xff, dwFlags: flags, time: 0, dwExtraInfo: 0 },
            },
        }
    }

    fn unicode(unit: u16, down: bool) -> INPUT {
        let mut flags = KEYEVENTF_UNICODE;
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: unit, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
        }
    }

    fn send(inputs: &[INPUT]) {
        if inputs.is_empty() {
            return;
        }
        let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if (n as usize) < inputs.len() {
            // The input desktop changed (lock screen, UAC): follow it and retry once.
            super::desktop::attach_input_desktop();
            unsafe {
                SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    pub fn handle(&mut self, e: InputEvent) {
        match e {
            InputEvent::MouseMove { x, y, seq } => {
                // Drop stale out-of-order UDP datagrams so the cursor never jumps backwards.
                // Allow repeated seq == 0 (synthetic probes that don't increment seq).
                if seq != 0 {
                    if let Some(last) = self.last_move_seq {
                        if (seq.wrapping_sub(last) as i16) < 0 {
                            return;
                        }
                    }
                    self.last_move_seq = Some(seq);
                }
                Self::send(&[self.mouse(x, y, MOUSE_EVENT_FLAGS(0), 0)]);
            }
            InputEvent::MouseButton { button, down, x, y } => {
                let (flags, data) = match (button, down) {
                    (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as i32),
                    (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1 as i32),
                    (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as i32),
                    (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2 as i32),
                };
                let id = button as u8;
                if down {
                    self.buttons.insert(id);
                } else {
                    self.buttons.remove(&id);
                }
                Self::send(&[self.mouse(x, y, flags, data)]);
            }
            InputEvent::Wheel { dx, dy } => {
                let mut v = Vec::new();
                if dy != 0 {
                    v.push(Self::wheel(dy as i32, false));
                }
                if dx != 0 {
                    v.push(Self::wheel(dx as i32, true));
                }
                Self::send(&v);
            }
            InputEvent::Key { scancode, down } => {
                if down {
                    self.keys.insert(scancode);
                } else {
                    self.keys.remove(&scancode);
                }
                Self::send(&[Self::key(scancode, down)]);
            }
            InputEvent::Text { text } => {
                let mut v = Vec::new();
                for unit in text.encode_utf16() {
                    v.push(Self::unicode(unit, true));
                    v.push(Self::unicode(unit, false));
                }
                Self::send(&v);
            }
            InputEvent::ReleaseAll => self.release_all(),
            InputEvent::LockKeys { caps, num } => {
                let (cur_caps, cur_num) = unsafe { (GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0, GetKeyState(VK_NUMLOCK.0 as i32) & 1 != 0) };
                let mut v = Vec::new();
                if caps != cur_caps {
                    v.push(Self::key(0x3A, true));
                    v.push(Self::key(0x3A, false));
                }
                if num != cur_num {
                    v.push(Self::key(0x145, true));
                    v.push(Self::key(0x145, false));
                }
                Self::send(&v);
            }
        }
    }

    pub fn release_all(&mut self) {
        self.last_move_seq = None;
        let mut v: Vec<INPUT> = self.keys.drain().map(|k| Self::key(k, false)).collect();
        for b in self.buttons.drain() {
            let flags = match b {
                0 => MOUSEEVENTF_LEFTUP,
                1 => MOUSEEVENTF_RIGHTUP,
                2 => MOUSEEVENTF_MIDDLEUP,
                _ => MOUSEEVENTF_XUP,
            };
            let data = match b {
                3 => XBUTTON1 as i32,
                4 => XBUTTON2 as i32,
                _ => 0,
            };
            v.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
            });
        }
        Self::send(&v);
    }

    /// Types text as Unicode characters, independent of the keyboard layout.
    #[allow(dead_code)]
    pub fn type_text(&mut self, text: &str) {
        let mut v = Vec::new();
        for unit in text.encode_utf16() {
            v.push(Self::unicode(unit, true));
            v.push(Self::unicode(unit, false));
        }
        Self::send(&v);
    }

    /// Types text with real key presses in the layout of the window in front
    /// (the sign-in screen's), like someone typing at the PC. Characters that
    /// layout can't produce with at most Shift are sent as Unicode.
    pub fn type_keys(&mut self, text: &str) {
        let hkl = unsafe {
            let tid = GetWindowThreadProcessId(GetForegroundWindow(), None);
            GetKeyboardLayout(tid)
        };
        for unit in text.encode_utf16() {
            let vk = unsafe { VkKeyScanExW(unit, hkl) };
            let sc = if vk == -1 || (vk >> 8) & 0x6 != 0 {
                0
            } else {
                unsafe { MapVirtualKeyExW((vk & 0xff) as u32, MAPVK_VK_TO_VSC_EX, Some(hkl)) as u16 }
            };
            if sc == 0 {
                Self::send(&[Self::unicode(unit, true), Self::unicode(unit, false)]);
            } else {
                let sc = if sc & 0xff00 == 0xe000 { 0x100 | (sc & 0xff) } else { sc & 0xff };
                let shift = (vk >> 8) & 1 != 0;
                let mut v = Vec::with_capacity(4);
                if shift {
                    v.push(Self::key(0x2A, true));
                }
                v.push(Self::key(sc, true));
                v.push(Self::key(sc, false));
                if shift {
                    v.push(Self::key(0x2A, false));
                }
                Self::send(&v);
            }
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
    }

    pub fn tap(&mut self, scancode: u16) {
        Self::send(&[Self::key(scancode, true), Self::key(scancode, false)]);
    }
}
