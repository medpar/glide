//! Key codes. Keys travel as PC set-1 scancodes (`InputEvent::Key`), with
//! 0x100 marking the E0 (extended) prefix, in the form Windows itself uses:
//! what `SendInput` takes on the PC and what a Windows keyboard reports
//! (NumLock is 0x145). These tables turn other systems' codes into that form
//! and back:
//!
//! - Linux evdev codes (`KEY_*` in input-event-codes.h), which GTK reports as
//!   hardware keycode − 8 and GNOME's remote desktop API takes;
//! - macOS virtual key codes (`kVK_*` in Carbon's Events.h);
//! - USB HID keyboard usages (page 0x07), which iOS reports (`UIKey.keyCode`).
//!
//! Every system maps the same physical key, so the remote computer's own
//! keyboard layout decides which character it types.

/// The PC's Windows key; on a Mac it is ⌘, on Linux Super.
pub const LEFT_META: u16 = 0x15B;
pub const RIGHT_META: u16 = 0x15C;
pub const LEFT_CTRL: u16 = 0x1D;
pub const RIGHT_CTRL: u16 = 0x11D;
pub const NUM_LOCK: u16 = 0x145;

// ---------------------------------------------------------------- Linux evdev

/// Set-1 scancode → Linux evdev key code.
pub fn set1_to_evdev(sc: u16) -> Option<u16> {
    let code = match sc {
        // The main block: evdev numbers these keys as set 1 does.
        0x01..=0x53 => sc,
        0x56 => 86,  // KEY_102ND, the extra key on ISO keyboards
        0x57 => 87,  // F11
        0x58 => 88,  // F12
        0x59 => 117, // KEY_KPEQUAL
        0x64..=0x6E => 183 + (sc - 0x64), // F13…F23
        0x76 => 194,                      // F24
        0x70 => 93,                       // KEY_KATAKANAHIRAGANA
        0x73 => 89,                       // KEY_RO
        0x79 => 92,                       // KEY_HENKAN
        0x7B => 94,                       // KEY_MUHENKAN
        0x7D => 124,                      // KEY_YEN
        0x7E => 95,                       // KEY_KPJPCOMMA
        _ => return EXTENDED_EVDEV.iter().find(|&&(s, _)| s == sc).map(|&(_, e)| e),
    };
    Some(code)
}

/// Linux evdev key code → set-1 scancode.
pub fn evdev_to_set1(code: u16) -> Option<u16> {
    match code {
        69 => Some(NUM_LOCK),
        1..=0x53 => Some(code),
        86 => Some(0x56),
        87 => Some(0x57),
        88 => Some(0x58),
        117 => Some(0x59),
        183..=193 => Some(0x64 + (code - 183)),
        194 => Some(0x76),
        93 => Some(0x70),
        89 => Some(0x73),
        92 => Some(0x79),
        94 => Some(0x7B),
        124 => Some(0x7D),
        95 => Some(0x7E),
        _ => EXTENDED_EVDEV.iter().find(|&&(_, e)| e == code).map(|&(s, _)| s),
    }
}

/// E0-prefixed keys (and the PC's NumLock) and their evdev codes.
const EXTENDED_EVDEV: &[(u16, u16)] = &[
    (0x11C, 96),  // KEY_KPENTER
    (0x11D, 97),  // KEY_RIGHTCTRL
    (0x135, 98),  // KEY_KPSLASH
    (0x137, 99),  // KEY_SYSRQ (Print Screen)
    (0x138, 100), // KEY_RIGHTALT
    (0x145, 69),  // KEY_NUMLOCK
    (0x146, 119), // KEY_PAUSE (Ctrl+Break)
    (0x147, 102), // KEY_HOME
    (0x148, 103), // KEY_UP
    (0x149, 104), // KEY_PAGEUP
    (0x14B, 105), // KEY_LEFT
    (0x14D, 106), // KEY_RIGHT
    (0x14F, 107), // KEY_END
    (0x150, 108), // KEY_DOWN
    (0x151, 109), // KEY_PAGEDOWN
    (0x152, 110), // KEY_INSERT
    (0x153, 111), // KEY_DELETE
    (0x15B, 125), // KEY_LEFTMETA
    (0x15C, 126), // KEY_RIGHTMETA
    (0x15D, 127), // KEY_COMPOSE (the menu key)
    (0x15E, 116), // KEY_POWER
    (0x15F, 142), // KEY_SLEEP
    (0x163, 143), // KEY_WAKEUP
    (0x120, 113), // KEY_MUTE
    (0x12E, 114), // KEY_VOLUMEDOWN
    (0x130, 115), // KEY_VOLUMEUP
    (0x122, 164), // KEY_PLAYPAUSE
    (0x124, 166), // KEY_STOPCD
    (0x110, 165), // KEY_PREVIOUSSONG
    (0x119, 163), // KEY_NEXTSONG
    (0x121, 140), // KEY_CALC
    (0x132, 172), // KEY_HOMEPAGE
    (0x16C, 155), // KEY_MAIL
    (0x165, 217), // KEY_SEARCH
    (0x166, 156), // KEY_BOOKMARKS
    (0x167, 173), // KEY_REFRESH
    (0x168, 128), // KEY_STOP
    (0x169, 159), // KEY_FORWARD
    (0x16A, 158), // KEY_BACK
    (0x16B, 157), // KEY_COMPUTER
    (0x16D, 226), // KEY_MEDIA
];

// ---------------------------------------------------------------- macOS

/// Set-1 scancode → macOS virtual key code. `iso`: the Mac's keyboard is ISO
/// (the key left of 1 is then `kVK_ISO_Section`, and the one beside the left
/// shift `kVK_ANSI_Grave`).
pub fn set1_to_mac(sc: u16, iso: bool) -> Option<u16> {
    match sc {
        0x29 => return Some(if iso { 0x0A } else { 0x32 }),
        0x56 => return Some(if iso { 0x32 } else { 0x0A }),
        _ => {}
    }
    MAC.iter().find(|&&(s, _)| s == sc).map(|&(_, k)| k)
}

/// macOS virtual key code → set-1 scancode, as the Mac app sends it.
pub fn mac_to_set1(vk: u16, iso: bool) -> Option<u16> {
    match vk {
        0x0A => return Some(0x29),
        0x32 => return Some(if iso { 0x56 } else { 0x29 }),
        0x47 => return Some(0x45), // keypad Clear, where the PC's NumLock is
        _ => {}
    }
    MAC.iter().find(|&&(_, k)| k == vk).map(|&(s, _)| s)
}

/// (set-1, kVK) for every key with a fixed place on both keyboards.
const MAC: &[(u16, u16)] = &[
    (0x1E, 0x00), (0x1F, 0x01), (0x20, 0x02), (0x21, 0x03), (0x23, 0x04), (0x22, 0x05), // A S D F H G
    (0x2C, 0x06), (0x2D, 0x07), (0x2E, 0x08), (0x2F, 0x09), (0x30, 0x0B), (0x10, 0x0C), // Z X C V B Q
    (0x11, 0x0D), (0x12, 0x0E), (0x13, 0x0F), (0x15, 0x10), (0x14, 0x11), // W E R Y T
    (0x02, 0x12), (0x03, 0x13), (0x04, 0x14), (0x05, 0x15), (0x07, 0x16), (0x06, 0x17), // 1 2 3 4 6 5
    (0x0D, 0x18), (0x0A, 0x19), (0x08, 0x1A), (0x0C, 0x1B), (0x09, 0x1C), (0x0B, 0x1D), // = 9 7 - 8 0
    (0x1B, 0x1E), (0x18, 0x1F), (0x16, 0x20), (0x1A, 0x21), (0x17, 0x22), (0x19, 0x23), // ] O U [ I P
    (0x1C, 0x24), (0x26, 0x25), (0x24, 0x26), (0x28, 0x27), (0x25, 0x28), (0x27, 0x29), // Return L J ' K ;
    (0x2B, 0x2A), (0x33, 0x2B), (0x35, 0x2C), (0x31, 0x2D), (0x32, 0x2E), (0x34, 0x2F), // \ , / N M .
    (0x0F, 0x30), (0x39, 0x31), (0x0E, 0x33), (0x01, 0x35), // Tab Space Backspace Esc
    (0x15C, 0x36), (0x15B, 0x37), (0x2A, 0x38), (0x3A, 0x39), (0x38, 0x3A), (0x1D, 0x3B), // ⌘ ⌘ ⇧ ⇪ ⌥ ⌃
    (0x36, 0x3C), (0x138, 0x3D), (0x11D, 0x3E), // right ⇧ ⌥ ⌃
    (0x53, 0x41), (0x37, 0x43), (0x4E, 0x45), (0x45, 0x47), (0x145, 0x47), // keypad . * + Clear
    (0x135, 0x4B), (0x11C, 0x4C), (0x4A, 0x4E), (0x59, 0x51), // keypad / Enter - =
    (0x52, 0x52), (0x4F, 0x53), (0x50, 0x54), (0x51, 0x55), (0x4B, 0x56), // keypad 0…4
    (0x4C, 0x57), (0x4D, 0x58), (0x47, 0x59), (0x48, 0x5B), (0x49, 0x5C), // keypad 5…9
    (0x3B, 0x7A), (0x3C, 0x78), (0x3D, 0x63), (0x3E, 0x76), (0x3F, 0x60), (0x40, 0x61), // F1…F6
    (0x41, 0x62), (0x42, 0x64), (0x43, 0x65), (0x44, 0x6D), (0x57, 0x67), (0x58, 0x6F), // F7…F12
    // The Mac app sends F13 as Print Screen and F14 as Scroll Lock.
    (0x137, 0x69), (0x46, 0x6B), (0x64, 0x69), (0x65, 0x6B), (0x66, 0x71), // F13 F14 F15
    (0x67, 0x6A), (0x68, 0x40), (0x69, 0x4F), (0x6A, 0x50), (0x6B, 0x5A), // F16…F20
    (0x152, 0x72), (0x147, 0x73), (0x149, 0x74), (0x153, 0x75), (0x14F, 0x77), (0x151, 0x79), // Ins Home PgUp Del End PgDn
    (0x14B, 0x7B), (0x14D, 0x7C), (0x150, 0x7D), (0x148, 0x7E), (0x15D, 0x6E), // ← → ↓ ↑ Menu
    (0x7D, 0x5D), (0x73, 0x5E), (0x7E, 0x5F), (0x7B, 0x66), (0x70, 0x68), // JIS ¥ _ , Eisu Kana
    (0x130, 0x48), (0x12E, 0x49), (0x120, 0x4A), // volume up, down, mute
];

// ---------------------------------------------------------------- USB HID

/// USB HID keyboard usage (page 0x07) → set-1 scancode.
pub fn hid_to_set1(usage: u16) -> Option<u16> {
    let sc = match usage {
        0x04..=0x1D => HID_LETTERS[(usage - 0x04) as usize],
        0x1E..=0x26 => 0x02 + (usage - 0x1E), // 1…9
        0x27 => 0x0B,                         // 0
        0x28 => 0x1C,
        0x29 => 0x01,
        0x2A => 0x0E,
        0x2B => 0x0F,
        0x2C => 0x39,
        0x2D => 0x0C,
        0x2E => 0x0D,
        0x2F => 0x1A,
        0x30 => 0x1B,
        0x31 | 0x32 => 0x2B, // \ and the ISO # key
        0x33 => 0x27,
        0x34 => 0x28,
        0x35 => 0x29,
        0x36 => 0x33,
        0x37 => 0x34,
        0x38 => 0x35,
        0x39 => 0x3A,
        0x3A..=0x43 => 0x3B + (usage - 0x3A), // F1…F10
        0x44 => 0x57,
        0x45 => 0x58,
        0x46 => 0x137, // Print Screen
        0x47 => 0x46,  // Scroll Lock
        0x49 => 0x152,
        0x4A => 0x147,
        0x4B => 0x149,
        0x4C => 0x153,
        0x4D => 0x14F,
        0x4E => 0x151,
        0x4F => 0x14D,
        0x50 => 0x14B,
        0x51 => 0x150,
        0x52 => 0x148,
        0x53 => NUM_LOCK,
        0x54 => 0x135,
        0x55 => 0x37,
        0x56 => 0x4A,
        0x57 => 0x4E,
        0x58 => 0x11C,
        0x59..=0x61 => [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49][(usage - 0x59) as usize], // keypad 1…9
        0x62 => 0x52,
        0x63 => 0x53,
        0x64 => 0x56,
        0x65 => 0x15D,
        0x66 => 0x15E,
        0x67 => 0x59,
        0x68..=0x72 => 0x64 + (usage - 0x68), // F13…F23
        0x73 => 0x76,
        0x7F => 0x120,
        0x80 => 0x130,
        0x81 => 0x12E,
        0x85 => 0x7E,
        0x87 => 0x73,
        0x88 => 0x70,
        0x89 => 0x7D,
        0x8A => 0x79,
        0x8B => 0x7B,
        0xE0 => 0x1D,
        0xE1 => 0x2A,
        0xE2 => 0x38,
        0xE3 => LEFT_META,
        0xE4 => RIGHT_CTRL,
        0xE5 => 0x36,
        0xE6 => 0x138,
        0xE7 => RIGHT_META,
        _ => return None,
    };
    Some(sc)
}

/// Set-1 codes of HID usages 0x04 (A) … 0x1D (Z).
const HID_LETTERS: [u16; 26] = [
    0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, // A…M
    0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, // N…Z
];

/// For a computer that uses ⌘ shortcuts (a Mac) reached from a keyboard that
/// uses Ctrl (Windows, Linux): Ctrl becomes ⌘ and the Windows key becomes
/// Control, so Ctrl+C copies there as it does here.
pub fn swap_ctrl_meta(sc: u16) -> u16 {
    match sc {
        LEFT_CTRL => LEFT_META,
        RIGHT_CTRL => RIGHT_META,
        LEFT_META => LEFT_CTRL,
        RIGHT_META => RIGHT_CTRL,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_round_trips() {
        for sc in (0x01..=0x7Eu16).chain(0x100..=0x17F) {
            if let Some(code) = set1_to_evdev(sc) {
                let back = evdev_to_set1(code).unwrap();
                // NumLock comes back in the PC's own form.
                let expect = if sc == 0x45 { NUM_LOCK } else { sc };
                assert_eq!(back, expect, "scancode {sc:#x} → evdev {code}");
            }
        }
        assert_eq!(set1_to_evdev(0x1E), Some(30)); // A
        assert_eq!(set1_to_evdev(0x14B), Some(105)); // Left
        assert_eq!(set1_to_evdev(LEFT_META), Some(125));
        assert_eq!(evdev_to_set1(69), Some(NUM_LOCK));
    }

    #[test]
    fn mac_round_trips() {
        for &(sc, vk) in MAC {
            let back = mac_to_set1(vk, false).unwrap();
            assert_eq!(set1_to_mac(back, false), Some(vk), "kVK {vk:#x}");
            let _ = sc;
        }
        assert_eq!(set1_to_mac(0x1E, false), Some(0x00)); // A
        assert_eq!(set1_to_mac(LEFT_META, false), Some(0x37)); // ⌘
        assert_eq!(set1_to_mac(0x38, false), Some(0x3A)); // ⌥
        assert_eq!(set1_to_mac(0x29, false), Some(0x32));
        assert_eq!(set1_to_mac(0x29, true), Some(0x0A));
        assert_eq!(set1_to_mac(0x56, true), Some(0x32));
        assert_eq!(mac_to_set1(0x32, true), Some(0x56));
    }

    #[test]
    fn hid_covers_a_full_keyboard() {
        assert_eq!(hid_to_set1(0x04), Some(0x1E)); // A
        assert_eq!(hid_to_set1(0x1D), Some(0x2C)); // Z
        assert_eq!(hid_to_set1(0x1E), Some(0x02)); // 1
        assert_eq!(hid_to_set1(0x27), Some(0x0B)); // 0
        assert_eq!(hid_to_set1(0x50), Some(0x14B)); // Left
        assert_eq!(hid_to_set1(0x59), Some(0x4F)); // keypad 1
        assert_eq!(hid_to_set1(0x61), Some(0x49)); // keypad 9
        assert_eq!(hid_to_set1(0xE3), Some(LEFT_META));
        // Every letter maps to the key evdev and macOS know.
        for u in 0x04..=0x1Du16 {
            let sc = hid_to_set1(u).unwrap();
            assert!(set1_to_evdev(sc).is_some() && set1_to_mac(sc, false).is_some());
        }
    }

    #[test]
    fn ctrl_and_meta_swap() {
        assert_eq!(swap_ctrl_meta(LEFT_CTRL), LEFT_META);
        assert_eq!(swap_ctrl_meta(RIGHT_META), RIGHT_CTRL);
        assert_eq!(swap_ctrl_meta(0x1E), 0x1E);
    }
}
