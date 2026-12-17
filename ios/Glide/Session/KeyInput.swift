import UIKit

/// PC set-1 scancodes (Windows' form: 0x100 marks the E0 prefix).
enum Scancode {
    static let esc: UInt16 = 0x01
    static let backspace: UInt16 = 0x0E
    static let tab: UInt16 = 0x0F
    static let enter: UInt16 = 0x1C
    static let ctrl: UInt16 = 0x1D
    static let shift: UInt16 = 0x2A
    static let alt: UInt16 = 0x38
    static let meta: UInt16 = 0x15B
    static let home: UInt16 = 0x147
    static let up: UInt16 = 0x148
    static let pageUp: UInt16 = 0x149
    static let left: UInt16 = 0x14B
    static let right: UInt16 = 0x14D
    static let end: UInt16 = 0x14F
    static let down: UInt16 = 0x150
    static let pageDown: UInt16 = 0x151
    static let delete: UInt16 = 0x153
    static let v: UInt16 = 0x2F

    /// F1…F12.
    static func function(_ n: Int) -> UInt16 {
        switch n {
        case 1...10: UInt16(0x3B + n - 1)
        case 11: 0x57
        default: 0x58
        }
    }

    /// A key on a hardware keyboard (`UIKey.keyCode`, a HID usage) as a
    /// scancode; the same table as `glide_core::keys::hid_to_set1`.
    static func hid(_ usage: UInt16) -> UInt16? {
        switch usage {
        case 0x04...0x1D: letters[Int(usage - 0x04)]
        case 0x1E...0x26: 0x02 + (usage - 0x1E) // 1…9
        case 0x27: 0x0B // 0
        case 0x28: 0x1C
        case 0x29: 0x01
        case 0x2A: 0x0E
        case 0x2B: 0x0F
        case 0x2C: 0x39
        case 0x2D: 0x0C
        case 0x2E: 0x0D
        case 0x2F: 0x1A
        case 0x30: 0x1B
        case 0x31, 0x32: 0x2B // \ and the ISO # key
        case 0x33: 0x27
        case 0x34: 0x28
        case 0x35: 0x29
        case 0x36: 0x33
        case 0x37: 0x34
        case 0x38: 0x35
        case 0x39: 0x3A
        case 0x3A...0x43: 0x3B + (usage - 0x3A) // F1…F10
        case 0x44: 0x57
        case 0x45: 0x58
        case 0x46: 0x137 // Print Screen
        case 0x47: 0x46 // Scroll Lock
        case 0x49: 0x152
        case 0x4A: 0x147
        case 0x4B: 0x149
        case 0x4C: 0x153
        case 0x4D: 0x14F
        case 0x4E: 0x151
        case 0x4F: 0x14D
        case 0x50: 0x14B
        case 0x51: 0x150
        case 0x52: 0x148
        case 0x53: 0x145 // Num Lock
        case 0x54: 0x135
        case 0x55: 0x37
        case 0x56: 0x4A
        case 0x57: 0x4E
        case 0x58: 0x11C
        case 0x59...0x61: [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49][Int(usage - 0x59)] // keypad 1…9
        case 0x62: 0x52
        case 0x63: 0x53
        case 0x64: 0x56
        case 0x65: 0x15D
        case 0x66: 0x15E
        case 0x67: 0x59
        case 0x68...0x72: 0x64 + (usage - 0x68) // F13…F23
        case 0x73: 0x76
        case 0x7F: 0x120
        case 0x80: 0x130
        case 0x81: 0x12E
        case 0x85: 0x7E
        case 0x87: 0x73
        case 0x88: 0x70
        case 0x89: 0x7D
        case 0x8A: 0x79
        case 0x8B: 0x7B
        case 0xE0: 0x1D
        case 0xE1: 0x2A
        case 0xE2: 0x38
        case 0xE3: 0x15B
        case 0xE4: 0x11D
        case 0xE5: 0x36
        case 0xE6: 0x138
        case 0xE7: 0x15C
        default: nil
        }
    }

    /// Set-1 codes of HID usages 0x04 (A) … 0x1D (Z).
    private static let letters: [UInt16] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, // A…M
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, // N…Z
    ]

    /// The key that types `c` on a US keyboard, and whether it needs Shift: what
    /// goes with Ctrl, Alt or the Windows key from the on-screen keyboard.
    static func us(_ c: Character) -> (code: UInt16, shift: Bool)? {
        if let a = c.asciiValue {
            switch a {
            case 0x61...0x7A: return (letters[Int(a - 0x61)], false)
            case 0x41...0x5A: return (letters[Int(a - 0x41)], true)
            case 0x31...0x39: return (0x02 + UInt16(a - 0x31), false)
            case 0x30: return (0x0B, false)
            default: break
            }
        }
        let table: [Character: (UInt16, Bool)] = [
            " ": (0x39, false), "\n": (0x1C, false), "\t": (0x0F, false),
            "!": (0x02, true), "@": (0x03, true), "#": (0x04, true), "$": (0x05, true), "%": (0x06, true),
            "^": (0x07, true), "&": (0x08, true), "*": (0x09, true), "(": (0x0A, true), ")": (0x0B, true),
            "-": (0x0C, false), "_": (0x0C, true), "=": (0x0D, false), "+": (0x0D, true),
            "[": (0x1A, false), "{": (0x1A, true), "]": (0x1B, false), "}": (0x1B, true),
            "\\": (0x2B, false), "|": (0x2B, true), ";": (0x27, false), ":": (0x27, true),
            "'": (0x28, false), "\"": (0x28, true), "`": (0x29, false), "~": (0x29, true),
            ",": (0x33, false), "<": (0x33, true), ".": (0x34, false), ">": (0x34, true),
            "/": (0x35, false), "?": (0x35, true),
        ]
        return table[c].map { (code: $0.0, shift: $0.1) }
    }
}

/// Turns hardware keyboard presses into PC scancodes and text. A Mac gets
/// the keys as they are. For Windows and Linux, ⌘ works as on a Mac, as in
/// Glide for Mac: ⌘C is Ctrl+C, ⌘ on its own opens Start, ⌘ arrows snap
/// windows, ⌥ types characters such as € and @, ⌥← moves by word.
final class KeyMapper {
    enum Output: Equatable {
        case key(UInt16, Bool)
        case text(String)
        case sas
    }

    var platform: HostPlatform = .windows

    /// Keys reported as down, to release them when the session loses the keyboard.
    private(set) var down: Set<UInt16> = []

    // ⌘ and ⌥ wait to see what they go with (Windows and Linux only).
    private var cmdHeld = false
    private var cmdUsed = false
    private var ctrlForCmd = false
    private var winForCmd = false
    private var optHeld = false
    private var altForOpt = false

    private static let arrows: Set<UInt16> = [0x4F, 0x50, 0x51, 0x52]
    // ⌥ + key → Ctrl + key: ←, →, ⌫ and ⌦.
    private static let optSpecial: [UInt16: UInt16] = [0x50: 0x14B, 0x4F: 0x14D, 0x2A: 0x0E, 0x4C: 0x153]

    func reset() {
        down.removeAll()
        cmdHeld = false
        cmdUsed = false
        ctrlForCmd = false
        winForCmd = false
        optHeld = false
        altForOpt = false
    }

    /// A key pressed or released: its HID usage, the modifiers held and the
    /// characters it types with them.
    func press(_ usage: UInt16, down isDown: Bool, modifiers: UIKeyModifierFlags, characters: String) -> [Output] {
        guard let sc = Scancode.hid(usage) else { return [] }
        guard platform.usesCtrlShortcuts else { return press(sc, isDown) }
        switch usage {
        case 0xE3, 0xE7: // ⌘
            if isDown {
                guard !cmdHeld else { return [] }
                cmdHeld = true
                // With ⇧, ⌃ or ⌥ already down, ⌘ isn't the Windows key.
                cmdUsed = !modifiers.isDisjoint(with: [.shift, .control, .alternate])
                ctrlForCmd = false
                winForCmd = false
                return []
            }
            guard cmdHeld else { return [] }
            cmdHeld = false
            var out: [Output] = []
            if ctrlForCmd { out += press(Scancode.ctrl, false) }
            if winForCmd { out += press(Scancode.meta, false) }
            if !cmdUsed { out += press(Scancode.meta, true) + press(Scancode.meta, false) }
            ctrlForCmd = false
            winForCmd = false
            return out
        case 0xE2, 0xE6: // ⌥
            if cmdHeld { cmdUsed = true }
            if isDown {
                optHeld = true
                altForOpt = false
                return []
            }
            optHeld = false
            defer { altForOpt = false }
            return altForOpt ? press(Scancode.alt, false) : []
        default:
            break
        }
        if !isDown {
            if optHeld, KeyMapper.optSpecial[usage] != nil { return [] }
            return down.contains(sc) ? press(sc, false) : []
        }
        if cmdHeld { cmdUsed = true }
        // ⌃⌥⌦ (or ⌃⌥⌫) is Ctrl+Alt+Del.
        if modifiers.contains(.control) && modifiers.contains(.alternate) && (usage == 0x4C || usage == 0x2A) {
            return [.sas]
        }
        if cmdHeld, ![0xE0, 0xE1, 0xE4, 0xE5].contains(usage) {
            var out: [Output] = []
            if KeyMapper.arrows.contains(usage) {
                // ⌘ arrows snap windows, as the Windows key and arrows do.
                if ctrlForCmd { out += press(Scancode.ctrl, false); ctrlForCmd = false }
                if !winForCmd { out += press(Scancode.meta, true); winForCmd = true }
                return out + press(sc, true)
            }
            if winForCmd { out += press(Scancode.meta, false); winForCmd = false }
            if !ctrlForCmd { out += press(Scancode.ctrl, true); ctrlForCmd = true }
            return out + press(sc, true)
        }
        if optHeld {
            if let special = KeyMapper.optSpecial[usage] {
                return press(Scancode.ctrl, true) + press(special, true) + press(special, false) + press(Scancode.ctrl, false)
            }
            var out: [Output] = []
            if isPrintable(characters) && !modifiers.contains(.control) {
                // Characters such as @ € # come through as text, whatever the PC's layout.
                if altForOpt { out += press(Scancode.alt, false); altForOpt = false }
                return out + [.text(characters)]
            }
            if !altForOpt, ![0xE0, 0xE1, 0xE4, 0xE5].contains(usage) {
                out += press(Scancode.alt, true)
                altForOpt = true
            }
            return out + press(sc, true)
        }
        return press(sc, true)
    }

    /// ⌘ went with something the PC doesn't see (⌘V pasting from this device),
    /// so releasing it isn't the Windows key.
    func cmdTaken() {
        if cmdHeld { cmdUsed = true }
    }

    /// The PC's own shortcut with `sc` (Ctrl+V, or ⌘V on a Mac), fitting in
    /// with the keys held now: a modifier already down stays down.
    func shortcut(_ sc: UInt16) -> [Output] {
        let mod = platform.usesCtrlShortcuts ? Scancode.ctrl : Scancode.meta
        if down.contains(mod) { return press(sc, true) + press(sc, false) }
        if cmdHeld && platform.usesCtrlShortcuts {
            // Let go with ⌘, like the Ctrl of any other ⌘ shortcut.
            var out: [Output] = []
            if winForCmd { out += press(Scancode.meta, false); winForCmd = false }
            cmdUsed = true
            ctrlForCmd = true
            return out + press(mod, true) + press(sc, true) + press(sc, false)
        }
        return press(mod, true) + press(sc, true) + press(sc, false) + press(mod, false)
    }

    /// Keys to release when the session loses the keyboard.
    func releaseAll() -> [Output] {
        let out = down.map { Output.key($0, false) }
        reset()
        return out
    }

    private func press(_ sc: UInt16, _ isDown: Bool) -> [Output] {
        if isDown { down.insert(sc) } else { down.remove(sc) }
        return [.key(sc, isDown)]
    }

    private func isPrintable(_ s: String) -> Bool {
        guard let u = s.unicodeScalars.first else { return false }
        if u.value < 0x20 || u.value == 0x7F { return false }
        // Private-use range: arrows, function keys.
        if (0xF700...0xF8FF).contains(u.value) { return false }
        return true
    }
}
