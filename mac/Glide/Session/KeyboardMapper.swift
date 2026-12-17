import AppKit
import Carbon.HIToolbox

enum KeyboardMode: String, CaseIterable, Identifiable {
    case mac, pc
    var id: String { rawValue }
    var title: String {
        switch self {
        case .mac: "Mac shortcuts"
        case .pc: "PC keyboard"
        }
    }
    var detail: String {
        switch self {
        case .mac: "⌘C, ⌘V and other Mac shortcuts work on the PC. ⌘ on its own opens Start."
        case .pc: "Keys are sent as they are. ⌘ is the Windows key and ⌥ is Alt."
        }
    }
}

/// Turns Mac key events into PC scancodes (and text), including the
/// Mac-shortcut translation (⌘C → Ctrl+C, ⌘ alone → Windows key, ⌘ arrows →
/// Windows key + arrows, which snap windows).
final class KeyboardMapper {
    enum Output {
        case key(UInt16, Bool)
        case text(String)
        case sas
    }

    private static let ctrl: UInt16 = 0x1D
    private static let alt: UInt16 = 0x38
    private static let win: UInt16 = 0x15B

    var mode: KeyboardMode = .mac
    /// A Mac takes keys as they are, whatever the mode: ⌘ goes as the PC's
    /// Windows key, which a Mac host turns back into ⌘, and ⌥ as Alt.
    var platform: HostPlatform = .other
    private var passThrough: Bool { mode == .pc || platform == .mac }
    private let isISO = KBGetLayoutType(Int16(LMGetKbdType())) == kKeyboardISO

    /// Physical keys we reported as down, to release them on focus loss.
    private(set) var down: Set<UInt16> = []

    // ⌘ / ⌥ are deferred in Mac mode until we know what they combine with.
    private var cmdHeld = false
    private var cmdUsed = false
    private var ctrlForCmd = false
    private var winForCmd = false
    private var optHeld = false
    private var altForOpt = false

    func reset() {
        down.removeAll()
        cmdHeld = false
        cmdUsed = false
        ctrlForCmd = false
        winForCmd = false
        optHeld = false
        altForOpt = false
    }

    func scancode(for keyCode: UInt16) -> UInt16? {
        if keyCode == UInt16(kVK_ISO_Section) { return 0x29 }
        if keyCode == UInt16(kVK_ANSI_Grave) { return isISO ? 0x56 : 0x29 }
        return KeyboardMapper.table[keyCode]
    }

    // MARK: Events

    func flagsChanged(_ e: NSEvent) -> [Output] {
        let code = e.keyCode
        let flags = e.modifierFlags
        // Device-dependent bits tell left and right modifiers apart.
        let raw = flags.rawValue
        var out = catchUp(flags, except: Int(code))
        switch Int(code) {
        case kVK_CapsLock:
            return out // handled through lock-key sync
        case kVK_Command, kVK_RightCommand:
            let isDown = flags.contains(.command)
            if passThrough {
                return out + press(scancode(for: code)!, raw & (code == UInt16(kVK_Command) ? 0x08 : 0x10) != 0)
            }
            if isDown && !cmdHeld {
                cmdHeld = true
                // With ⇧, ⌃ or ⌥ already down, ⌘ isn't the Windows key.
                cmdUsed = !flags.isDisjoint(with: [.shift, .control, .option])
                ctrlForCmd = false
                winForCmd = false
            } else if !isDown && cmdHeld {
                cmdHeld = false
                if ctrlForCmd { out += press(KeyboardMapper.ctrl, false) }
                if winForCmd { out += press(KeyboardMapper.win, false) }
                if !cmdUsed {
                    out += press(KeyboardMapper.win, true) + press(KeyboardMapper.win, false)
                }
                ctrlForCmd = false
                winForCmd = false
            }
            return out
        case kVK_Option, kVK_RightOption:
            let isDown = flags.contains(.option)
            if passThrough {
                return out + press(scancode(for: code)!, raw & (code == UInt16(kVK_Option) ? 0x20 : 0x40) != 0)
            }
            if cmdHeld { cmdUsed = true }
            if isDown && !optHeld {
                optHeld = true
                altForOpt = false
            } else if !isDown && optHeld {
                optHeld = false
                if altForOpt { out += press(KeyboardMapper.alt, false) }
                altForOpt = false
            }
            return out
        case kVK_Function:
            if cmdHeld { cmdUsed = true }
            return out
        default:
            // ⇧ or ⌃ with ⌘ down: the Mac may keep the combination for itself
            // (⌘⇧4 takes a screenshot), so ⌘ isn't the Windows key.
            if cmdHeld { cmdUsed = true }
            guard let sc = scancode(for: code) else { return out }
            let isDown: Bool
            switch Int(code) {
            case kVK_Shift: isDown = raw & 0x02 != 0
            case kVK_RightShift: isDown = raw & 0x04 != 0
            case kVK_Control: isDown = raw & 0x01 != 0
            case kVK_RightControl: isDown = raw & 0x2000 != 0
            default: isDown = !down.contains(sc)
            }
            return out + press(sc, isDown)
        }
    }

    func keyDown(_ e: NSEvent) -> [Output] {
        catchUp(e.modifierFlags) + mappedKeyDown(e)
    }

    private func mappedKeyDown(_ e: NSEvent) -> [Output] {
        let code = Int(e.keyCode)
        let flags = e.modifierFlags.intersection(.deviceIndependentFlagsMask)
        // ⌃⌥⌦ (or fn⌃⌥⌫) is Ctrl+Alt+Del.
        if platform.hasWindowsFeatures && flags.contains(.control) && flags.contains(.option) && (code == kVK_ForwardDelete || code == kVK_Delete) {
            return [.sas]
        }
        guard let sc = scancode(for: e.keyCode) else { return [] }
        if passThrough { return press(sc, true) }

        var out: [Output] = []
        if cmdHeld {
            cmdUsed = true
            if KeyboardMapper.arrows.contains(code) {
                // ⌘ arrows snap windows, as the Windows key and arrows do.
                if ctrlForCmd {
                    out += press(KeyboardMapper.ctrl, false)
                    ctrlForCmd = false
                }
                if !winForCmd {
                    out += press(KeyboardMapper.win, true)
                    winForCmd = true
                }
                return out + press(sc, true)
            }
            if winForCmd {
                out += press(KeyboardMapper.win, false)
                winForCmd = false
            }
            if !ctrlForCmd {
                out += press(KeyboardMapper.ctrl, true)
                ctrlForCmd = true
            }
            return out + press(sc, true)
        }
        if optHeld {
            if let special = KeyboardMapper.optSpecial[code] {
                // ⌥← / ⌥→ / ⌥⌫ move or delete by word.
                return press(KeyboardMapper.ctrl, true) + press(special, true) + press(special, false) + press(KeyboardMapper.ctrl, false)
            }
            if let chars = e.characters, isPrintable(chars), !flags.contains(.control) {
                // Typed characters such as @ € # [ ] come through as text,
                // whatever the PC's keyboard layout.
                if altForOpt {
                    out += press(KeyboardMapper.alt, false)
                    altForOpt = false
                }
                return out + [.text(chars)]
            }
            if !altForOpt {
                out += press(KeyboardMapper.alt, true)
                altForOpt = true
            }
        }
        return out + press(sc, true)
    }

    func keyUp(_ e: NSEvent) -> [Output] {
        let out = catchUp(e.modifierFlags)
        guard let sc = scancode(for: e.keyCode) else { return out }
        if !passThrough, optHeld, KeyboardMapper.optSpecial[Int(e.keyCode)] != nil { return out }
        guard down.contains(sc) else { return out }
        return out + press(sc, false)
    }

    /// A mouse button pressed on the PC: ⌘-click is Ctrl-click.
    func mouseDown(_ flags: NSEvent.ModifierFlags) -> [Output] {
        var out = catchUp(flags)
        guard !passThrough, cmdHeld else { return out }
        cmdUsed = true
        if winForCmd {
            out += press(KeyboardMapper.win, false)
            winForCmd = false
        }
        if !ctrlForCmd {
            out += press(KeyboardMapper.ctrl, true)
            ctrlForCmd = true
        }
        return out
    }

    /// ⌘ went with something the PC doesn't see (a Mac shortcut, scrolling),
    /// so releasing it isn't the Windows key.
    func cmdTaken() {
        if cmdHeld { cmdUsed = true }
    }

    /// Releases any modifiers that were let go while the Mac held focus.
    func syncModifiers(_ flags: NSEvent.ModifierFlags) -> [Output] {
        catchUp(flags)
    }

    /// Releases modifiers whose key-up never reached us, because the Mac had
    /// the keyboard at the time (choosing a screenshot area, for one).
    private func catchUp(_ flags: NSEvent.ModifierFlags, except code: Int = -1) -> [Output] {
        func gone(_ flag: NSEvent.ModifierFlags, _ left: Int, _ right: Int) -> Bool {
            !flags.contains(flag) && code != left && code != right
        }
        func release(_ codes: [UInt16]) -> [Output] {
            codes.filter(down.contains).flatMap { press($0, false) }
        }
        var out: [Output] = []
        if gone(.shift, kVK_Shift, kVK_RightShift) {
            out += release([0x2A, 0x36])
        }
        if gone(.control, kVK_Control, kVK_RightControl) {
            out += release(ctrlForCmd ? [0x11D] : [KeyboardMapper.ctrl, 0x11D])
        }
        if gone(.option, kVK_Option, kVK_RightOption) {
            if passThrough {
                out += release([KeyboardMapper.alt, 0x138])
            } else if optHeld {
                optHeld = false
                if altForOpt { out += press(KeyboardMapper.alt, false) }
                altForOpt = false
            }
        }
        if gone(.command, kVK_Command, kVK_RightCommand) {
            if passThrough {
                out += release([KeyboardMapper.win, 0x15C])
            } else if cmdHeld {
                cmdHeld = false
                if ctrlForCmd { out += press(KeyboardMapper.ctrl, false) }
                if winForCmd { out += press(KeyboardMapper.win, false) }
                ctrlForCmd = false
                winForCmd = false
            }
        }
        return out
    }

    /// Keys to release when the window loses focus.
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

    private static let arrows: Set<Int> = [kVK_LeftArrow, kVK_RightArrow, kVK_UpArrow, kVK_DownArrow]

    // ⌥ + key → Ctrl + scancode
    private static let optSpecial: [Int: UInt16] = [
        kVK_LeftArrow: 0x14B,
        kVK_RightArrow: 0x14D,
        kVK_Delete: 0x0E,
        kVK_ForwardDelete: 0x153,
    ]

    // macOS virtual key code → PC set-1 scancode (0x100 = E0 extended).
    static let table: [UInt16: UInt16] = [
        UInt16(kVK_ANSI_A): 0x1E, UInt16(kVK_ANSI_S): 0x1F, UInt16(kVK_ANSI_D): 0x20, UInt16(kVK_ANSI_F): 0x21,
        UInt16(kVK_ANSI_H): 0x23, UInt16(kVK_ANSI_G): 0x22, UInt16(kVK_ANSI_Z): 0x2C, UInt16(kVK_ANSI_X): 0x2D,
        UInt16(kVK_ANSI_C): 0x2E, UInt16(kVK_ANSI_V): 0x2F, UInt16(kVK_ANSI_B): 0x30, UInt16(kVK_ANSI_Q): 0x10,
        UInt16(kVK_ANSI_W): 0x11, UInt16(kVK_ANSI_E): 0x12, UInt16(kVK_ANSI_R): 0x13, UInt16(kVK_ANSI_Y): 0x15,
        UInt16(kVK_ANSI_T): 0x14, UInt16(kVK_ANSI_1): 0x02, UInt16(kVK_ANSI_2): 0x03, UInt16(kVK_ANSI_3): 0x04,
        UInt16(kVK_ANSI_4): 0x05, UInt16(kVK_ANSI_6): 0x07, UInt16(kVK_ANSI_5): 0x06, UInt16(kVK_ANSI_Equal): 0x0D,
        UInt16(kVK_ANSI_9): 0x0A, UInt16(kVK_ANSI_7): 0x08, UInt16(kVK_ANSI_Minus): 0x0C, UInt16(kVK_ANSI_8): 0x09,
        UInt16(kVK_ANSI_0): 0x0B, UInt16(kVK_ANSI_RightBracket): 0x1B, UInt16(kVK_ANSI_O): 0x18, UInt16(kVK_ANSI_U): 0x16,
        UInt16(kVK_ANSI_LeftBracket): 0x1A, UInt16(kVK_ANSI_I): 0x17, UInt16(kVK_ANSI_P): 0x19, UInt16(kVK_Return): 0x1C,
        UInt16(kVK_ANSI_L): 0x26, UInt16(kVK_ANSI_J): 0x24, UInt16(kVK_ANSI_Quote): 0x28, UInt16(kVK_ANSI_K): 0x25,
        UInt16(kVK_ANSI_Semicolon): 0x27, UInt16(kVK_ANSI_Backslash): 0x2B, UInt16(kVK_ANSI_Comma): 0x33,
        UInt16(kVK_ANSI_Slash): 0x35, UInt16(kVK_ANSI_N): 0x31, UInt16(kVK_ANSI_M): 0x32, UInt16(kVK_ANSI_Period): 0x34,
        UInt16(kVK_Tab): 0x0F, UInt16(kVK_Space): 0x39, UInt16(kVK_Delete): 0x0E, UInt16(kVK_Escape): 0x01,
        UInt16(kVK_RightCommand): 0x15C, UInt16(kVK_Command): 0x15B, UInt16(kVK_Shift): 0x2A, UInt16(kVK_CapsLock): 0x3A,
        UInt16(kVK_Option): 0x38, UInt16(kVK_Control): 0x1D, UInt16(kVK_RightShift): 0x36, UInt16(kVK_RightOption): 0x138,
        UInt16(kVK_RightControl): 0x11D,
        UInt16(kVK_ANSI_KeypadDecimal): 0x53, UInt16(kVK_ANSI_KeypadMultiply): 0x37, UInt16(kVK_ANSI_KeypadPlus): 0x4E,
        UInt16(kVK_ANSI_KeypadClear): 0x45, UInt16(kVK_ANSI_KeypadDivide): 0x135, UInt16(kVK_ANSI_KeypadEnter): 0x11C,
        UInt16(kVK_ANSI_KeypadMinus): 0x4A, UInt16(kVK_ANSI_KeypadEquals): 0x59, UInt16(kVK_ANSI_Keypad0): 0x52,
        UInt16(kVK_ANSI_Keypad1): 0x4F, UInt16(kVK_ANSI_Keypad2): 0x50, UInt16(kVK_ANSI_Keypad3): 0x51,
        UInt16(kVK_ANSI_Keypad4): 0x4B, UInt16(kVK_ANSI_Keypad5): 0x4C, UInt16(kVK_ANSI_Keypad6): 0x4D,
        UInt16(kVK_ANSI_Keypad7): 0x47, UInt16(kVK_ANSI_Keypad8): 0x48, UInt16(kVK_ANSI_Keypad9): 0x49,
        UInt16(kVK_F1): 0x3B, UInt16(kVK_F2): 0x3C, UInt16(kVK_F3): 0x3D, UInt16(kVK_F4): 0x3E, UInt16(kVK_F5): 0x3F,
        UInt16(kVK_F6): 0x40, UInt16(kVK_F7): 0x41, UInt16(kVK_F8): 0x42, UInt16(kVK_F9): 0x43, UInt16(kVK_F10): 0x44,
        UInt16(kVK_F11): 0x57, UInt16(kVK_F12): 0x58, UInt16(kVK_F13): 0x137, UInt16(kVK_F14): 0x46, UInt16(kVK_F15): 0x66,
        UInt16(kVK_F16): 0x67, UInt16(kVK_F17): 0x68, UInt16(kVK_F18): 0x69, UInt16(kVK_F19): 0x6A, UInt16(kVK_F20): 0x6B,
        UInt16(kVK_Help): 0x152, UInt16(kVK_Home): 0x147, UInt16(kVK_PageUp): 0x149, UInt16(kVK_ForwardDelete): 0x153,
        UInt16(kVK_End): 0x14F, UInt16(kVK_PageDown): 0x151, UInt16(kVK_LeftArrow): 0x14B, UInt16(kVK_RightArrow): 0x14D,
        UInt16(kVK_DownArrow): 0x150, UInt16(kVK_UpArrow): 0x148, UInt16(kVK_ContextualMenu): 0x15D,
        UInt16(kVK_JIS_Yen): 0x7D, UInt16(kVK_JIS_Underscore): 0x73, UInt16(kVK_JIS_KeypadComma): 0x7E,
        UInt16(kVK_JIS_Eisu): 0x7B, UInt16(kVK_JIS_Kana): 0x70,
        UInt16(kVK_VolumeUp): 0x130, UInt16(kVK_VolumeDown): 0x12E, UInt16(kVK_Mute): 0x120,
    ]
}
