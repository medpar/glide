import AppKit
import Carbon.HIToolbox

// Every Mac key code, alone and in pairs, with every combination of modifiers
// (left, right and mixed hands, pressed in either order, let go normally or
// while the Mac had the keyboard), through KeyboardMapper and through
// Reference.swift, in both keyboard modes. It checks that:
// - a Windows PC, and a host that doesn't say what it runs, get exactly what
//   Glide sent before, byte for byte;
// - a Linux host gets the same, except that ⌃⌥⌦ isn't Ctrl+Alt+Del;
// - a Mac host gets keys as they are in both modes: what "PC keyboard" sent,
//   without Ctrl+Alt+Del.
//
// Run it with mac/Tests/keyboard-check.sh.

struct Mod {
    let name: String
    let code: Int
    let flag: NSEvent.ModifierFlags
    /// The device-dependent bit that tells left from right.
    let side: UInt
}

let fn = Mod(name: "fn", code: kVK_Function, flag: .function, side: 0)
let hands: [(String, [Mod])] = [
    ("left", [Mod(name: "⇧", code: kVK_Shift, flag: .shift, side: 0x02), Mod(name: "⌃", code: kVK_Control, flag: .control, side: 0x01),
              Mod(name: "⌥", code: kVK_Option, flag: .option, side: 0x20), Mod(name: "⌘", code: kVK_Command, flag: .command, side: 0x08), fn]),
    ("right", [Mod(name: "r⇧", code: kVK_RightShift, flag: .shift, side: 0x04), Mod(name: "r⌃", code: kVK_RightControl, flag: .control, side: 0x2000),
               Mod(name: "r⌥", code: kVK_RightOption, flag: .option, side: 0x40), Mod(name: "r⌘", code: kVK_RightCommand, flag: .command, side: 0x10), fn]),
    ("mixed", [Mod(name: "⇧", code: kVK_Shift, flag: .shift, side: 0x02), Mod(name: "r⌃", code: kVK_RightControl, flag: .control, side: 0x2000),
               Mod(name: "⌥", code: kVK_Option, flag: .option, side: 0x20), Mod(name: "r⌘", code: kVK_RightCommand, flag: .command, side: 0x10), fn]),
]

/// What a US keyboard types, so ⌥ and ⇧ give the mapper the text it would see.
let printable: [Int: String] = {
    var t: [Int: String] = [:]
    let letters: [(Int, String)] = [
        (kVK_ANSI_A, "a"), (kVK_ANSI_B, "b"), (kVK_ANSI_C, "c"), (kVK_ANSI_D, "d"), (kVK_ANSI_E, "e"), (kVK_ANSI_F, "f"),
        (kVK_ANSI_G, "g"), (kVK_ANSI_H, "h"), (kVK_ANSI_I, "i"), (kVK_ANSI_J, "j"), (kVK_ANSI_K, "k"), (kVK_ANSI_L, "l"),
        (kVK_ANSI_M, "m"), (kVK_ANSI_N, "n"), (kVK_ANSI_O, "o"), (kVK_ANSI_P, "p"), (kVK_ANSI_Q, "q"), (kVK_ANSI_R, "r"),
        (kVK_ANSI_S, "s"), (kVK_ANSI_T, "t"), (kVK_ANSI_U, "u"), (kVK_ANSI_V, "v"), (kVK_ANSI_W, "w"), (kVK_ANSI_X, "x"),
        (kVK_ANSI_Y, "y"), (kVK_ANSI_Z, "z"), (kVK_ANSI_0, "0"), (kVK_ANSI_1, "1"), (kVK_ANSI_2, "2"), (kVK_ANSI_3, "3"),
        (kVK_ANSI_4, "4"), (kVK_ANSI_5, "5"), (kVK_ANSI_6, "6"), (kVK_ANSI_7, "7"), (kVK_ANSI_8, "8"), (kVK_ANSI_9, "9"),
        (kVK_ANSI_Equal, "="), (kVK_ANSI_Minus, "-"), (kVK_ANSI_RightBracket, "]"), (kVK_ANSI_LeftBracket, "["),
        (kVK_ANSI_Quote, "'"), (kVK_ANSI_Semicolon, ";"), (kVK_ANSI_Backslash, "\\"), (kVK_ANSI_Comma, ","),
        (kVK_ANSI_Slash, "/"), (kVK_ANSI_Period, "."), (kVK_ANSI_Grave, "`"), (kVK_ISO_Section, "§"), (kVK_Space, " "),
        (kVK_ANSI_Keypad0, "0"), (kVK_ANSI_Keypad1, "1"), (kVK_ANSI_Keypad5, "5"), (kVK_ANSI_Keypad9, "9"),
        (kVK_ANSI_KeypadDecimal, "."), (kVK_ANSI_KeypadMultiply, "*"), (kVK_ANSI_KeypadPlus, "+"),
        (kVK_ANSI_KeypadDivide, "/"), (kVK_ANSI_KeypadMinus, "-"), (kVK_ANSI_KeypadEquals, "="),
        (kVK_Return, "\r"), (kVK_ANSI_KeypadEnter, "\u{3}"), (kVK_Tab, "\t"), (kVK_Delete, "\u{7F}"), (kVK_Escape, "\u{1B}"),
    ]
    for (code, s) in letters { t[code] = s }
    return t
}()

func characters(_ code: Int, _ flags: NSEvent.ModifierFlags) -> String {
    // Arrows, function keys and the like: AppKit's private-use characters.
    guard let base = printable[code] else { return String(UnicodeScalar(UInt32(0xF700 + code))!) }
    let scalar = base.unicodeScalars.first!.value
    if flags.contains(.control), scalar >= 0x61, scalar <= 0x7A { return String(UnicodeScalar(scalar & 0x1F)!) }
    if flags.contains(.option), scalar >= 0x20, scalar < 0x7F { return String(UnicodeScalar(0xC0 + scalar % 0x30)!) }
    if flags.contains(.shift) { return base.uppercased() }
    return base
}

func flags(_ held: [Mod]) -> NSEvent.ModifierFlags {
    var independent: NSEvent.ModifierFlags = []
    var raw: UInt = 0
    for m in held {
        independent.insert(m.flag)
        raw |= m.side
    }
    return NSEvent.ModifierFlags(rawValue: independent.rawValue | raw)
}

struct EventKey: Hashable {
    let type: UInt
    let code: Int
    let flags: UInt
}

/// Events don't change, so each is made once.
var events: [EventKey: NSEvent] = [:]

func event(_ type: NSEvent.EventType, _ code: Int, _ f: NSEvent.ModifierFlags) -> NSEvent {
    let key = EventKey(type: type.rawValue, code: code, flags: f.rawValue)
    if let e = events[key] { return e }
    let chars = type == .flagsChanged ? "" : characters(code, f)
    let e = NSEvent.keyEvent(with: type, location: .zero, modifierFlags: f, timestamp: 0, windowNumber: 0, context: nil,
                             characters: chars, charactersIgnoringModifiers: chars, isARepeat: false, keyCode: UInt16(code))!
    events[key] = e
    return e
}

enum Step {
    case flags(Int, NSEvent.ModifierFlags)
    case down(Int, NSEvent.ModifierFlags)
    case up(Int, NSEvent.ModifierFlags)
    case click(NSEvent.ModifierFlags)
    case sync(NSEvent.ModifierFlags)
    case cmdTaken
}

/// One mapper behind closures, so the new and the reference one run the same steps.
struct Harness {
    let step: (Step) -> [String]
    let releaseAll: () -> [String]
}

func describe(_ sc: UInt16, _ down: Bool) -> String { String(format: "%X", sc) + (down ? "+" : "-") }

func harness(_ m: KeyboardMapper) -> Harness {
    func d(_ out: [KeyboardMapper.Output]) -> [String] {
        out.map {
            switch $0 {
            case let .key(sc, down): describe(sc, down)
            case let .text(t): "text(\(t.unicodeScalars.map { String(format: "%X", $0.value) }.joined(separator: ",")))"
            case .sas: "SAS"
            }
        }
    }
    return Harness(step: { s in
        switch s {
        case let .flags(c, f): d(m.flagsChanged(event(.flagsChanged, c, f)))
        case let .down(c, f): d(m.keyDown(event(.keyDown, c, f)))
        case let .up(c, f): d(m.keyUp(event(.keyUp, c, f)))
        case let .click(f): d(m.mouseDown(f))
        case let .sync(f): d(m.syncModifiers(f))
        case .cmdTaken: { m.cmdTaken(); return [] }()
        }
    }, releaseAll: { d(m.releaseAll()) })
}

func harness(_ m: ReferenceKeyboardMapper) -> Harness {
    func d(_ out: [ReferenceKeyboardMapper.Output]) -> [String] {
        out.map {
            switch $0 {
            case let .key(sc, down): describe(sc, down)
            case let .text(t): "text(\(t.unicodeScalars.map { String(format: "%X", $0.value) }.joined(separator: ",")))"
            case .sas: "SAS"
            }
        }
    }
    return Harness(step: { s in
        switch s {
        case let .flags(c, f): d(m.flagsChanged(event(.flagsChanged, c, f)))
        case let .down(c, f): d(m.keyDown(event(.keyDown, c, f)))
        case let .up(c, f): d(m.keyUp(event(.keyUp, c, f)))
        case let .click(f): d(m.mouseDown(f))
        case let .sync(f): d(m.syncModifiers(f))
        case .cmdTaken: { m.cmdTaken(); return [] }()
        }
    }, releaseAll: { d(m.releaseAll()) })
}

func run(_ h: Harness, _ steps: [Step]) -> String {
    (steps.map { h.step($0).joined(separator: " ") } + [h.releaseAll().sorted().joined(separator: " ")]).joined(separator: " | ")
}

// MARK: Scenarios

/// Pressed in order, then let go in reverse.
func press(_ mods: [Mod]) -> [Step] {
    var held: [Mod] = []
    return mods.map { m in
        held.append(m)
        return .flags(m.code, flags(held))
    }
}

func release(_ mods: [Mod]) -> [Step] {
    var held = mods
    return mods.reversed().map { m in
        held.removeAll { $0.code == m.code }
        return .flags(m.code, flags(held))
    }
}

let pairKeys = [kVK_LeftArrow, kVK_RightArrow, kVK_UpArrow, kVK_DownArrow, kVK_ANSI_C, kVK_ANSI_V, kVK_ANSI_A, kVK_ANSI_Z,
                kVK_Delete, kVK_ForwardDelete, kVK_Tab, kVK_Space, kVK_Return, kVK_Escape, kVK_ANSI_Grave]

var scenarios: [(String, [Step])] = []
for (hand, mods) in hands {
    for subset in 0..<(1 << mods.count) {
        let chosen = mods.enumerated().filter { subset & (1 << $0.offset) != 0 }.map(\.element)
        for order in chosen.count > 1 ? [chosen, chosen.reversed()] : [chosen] {
            let name = "\(hand) \(order.map(\.name).joined())"
            let f = flags(order)
            let down = press(order), up = release(order)
            scenarios.append(("\(name) alone", down + up))
            scenarios.append(("\(name) click", down + [.click(f)] + up))
            scenarios.append(("\(name) sync", down + [.sync([])]))
            scenarios.append(("\(name) taken", down + [.cmdTaken] + up))
            for code in 0..<128 {
                scenarios.append(("\(name) \(code)", down + [.down(code, f), .up(code, f)] + up))
                scenarios.append(("\(name) \(code) repeat", down + [.down(code, f), .down(code, f), .up(code, f)] + up))
                // Let go while the Mac had the keyboard: the key comes without them.
                scenarios.append(("\(name) \(code) lost", down + [.down(code, []), .up(code, [])]))
                scenarios.append(("\(name) \(code) up-lost", down + [.down(code, f), .up(code, [])]))
            }
            for a in pairKeys {
                for b in pairKeys {
                    scenarios.append(("\(name) \(a),\(b)", down + [.down(a, f), .up(a, f), .down(b, f), .up(b, f)] + up))
                    scenarios.append(("\(name) \(a),click,\(b)", down + [.down(a, f), .up(a, f), .click(f), .down(b, f), .up(b, f)] + up))
                }
            }
        }
    }
}

func outputs(_ make: () -> Harness) -> [String] {
    scenarios.map { run(make(), $0.1) }
}

func mapper(_ mode: KeyboardMode, _ platform: HostPlatform) -> Harness {
    let m = KeyboardMapper()
    m.mode = mode
    m.platform = platform
    return harness(m)
}

func reference(_ mode: KeyboardMode) -> Harness {
    let m = ReferenceKeyboardMapper()
    m.mode = mode
    return harness(m)
}

var failures: [String] = []
func fail(_ s: String) {
    if failures.count < 25 { print("MISMATCH \(s)") }
    failures.append(s)
}

// Device bits must survive into the events, or left and right go untested.
precondition(flags(hands[1].1).rawValue & 0x2000 != 0 && event(.flagsChanged, kVK_RightControl, flags(hands[1].1)).modifierFlags.rawValue & 0x2000 != 0)

var before: [KeyboardMode: [String]] = [:]
for mode in [KeyboardMode.mac, .pc] {
    let ref = outputs { reference(mode) }
    before[mode] = ref
    for platform in [HostPlatform.windows, .other] {
        for (i, out) in outputs({ mapper(mode, platform) }).enumerated() where out != ref[i] {
            fail("\(platform) \(mode) \(scenarios[i].0): \(out) — before: \(ref[i])")
        }
    }
    for (i, out) in outputs({ mapper(mode, .linux) }).enumerated() {
        if ref[i].contains("SAS") {
            if out.contains("SAS") { fail("linux \(mode) \(scenarios[i].0): Ctrl+Alt+Del") }
        } else if out != ref[i] {
            fail("linux \(mode) \(scenarios[i].0): \(out) — before: \(ref[i])")
        }
    }
}
let pcKeys = before[.pc]!
var macByMode: [KeyboardMode: [String]] = [:]
for mode in [KeyboardMode.mac, .pc] {
    let out = outputs { mapper(mode, .mac) }
    macByMode[mode] = out
    for (i, o) in out.enumerated() {
        if pcKeys[i].contains("SAS") {
            if o.contains("SAS") || o.contains("text") { fail("mac \(mode) \(scenarios[i].0): \(o)") }
        } else if o != pcKeys[i] {
            fail("mac \(mode) \(scenarios[i].0): \(o) — PC keyboard: \(pcKeys[i])")
        }
    }
}
for (i, o) in macByMode[.mac]!.enumerated() where o != macByMode[.pc]![i] {
    fail("mac host, mode matters for \(scenarios[i].0): \(o) / \(macByMode[.pc]![i])")
}

// What a Mac host gets, spelled out.
let cmd = hands[0].1[3], opt = hands[0].1[2], ctrl = hands[0].1[1]
let expectations: [(String, HostPlatform, [Step], String)] = [
    ("⌘C on a Mac", .mac, press([cmd]) + [.down(kVK_ANSI_C, flags([cmd])), .up(kVK_ANSI_C, flags([cmd]))] + release([cmd]), "15B+ | 2E+ | 2E- | 15B- | "),
    ("⌥E on a Mac", .mac, press([opt]) + [.down(kVK_ANSI_E, flags([opt])), .up(kVK_ANSI_E, flags([opt]))] + release([opt]), "38+ | 12+ | 12- | 38- | "),
    ("⌃⌥⌦ on a Mac", .mac, press([ctrl, opt]) + [.down(kVK_ForwardDelete, flags([ctrl, opt])), .up(kVK_ForwardDelete, flags([ctrl, opt]))] + release([ctrl, opt]),
     "1D+ | 38+ | 153+ | 153- | 38- | 1D- | "),
    ("⌘ alone on a Mac", .mac, press([cmd]) + release([cmd]), "15B+ | 15B- | "),
    ("⌘-click on a Mac", .mac, press([cmd]) + [.click(flags([cmd]))] + release([cmd]), "15B+ |  | 15B- | "),
    ("⌘C on Linux", .linux, press([cmd]) + [.down(kVK_ANSI_C, flags([cmd])), .up(kVK_ANSI_C, flags([cmd]))] + release([cmd]), " | 1D+ 2E+ | 2E- | 1D- | "),
    ("⌘C on Windows", .windows, press([cmd]) + [.down(kVK_ANSI_C, flags([cmd])), .up(kVK_ANSI_C, flags([cmd]))] + release([cmd]), " | 1D+ 2E+ | 2E- | 1D- | "),
    ("⌃⌥⌦ on Windows", .windows, press([ctrl, opt]) + [.down(kVK_ForwardDelete, flags([ctrl, opt]))], "1D+ |  | SAS | 1D-"),
]
for (name, platform, steps, expected) in expectations {
    let got = run(mapper(.mac, platform), steps)
    if got != expected { fail("\(name): \(got), expected \(expected)") }
}

let compared = scenarios.count * 2
print("\(scenarios.count) key sequences in each keyboard mode: Windows PCs and unnamed hosts \(failures.isEmpty ? "unchanged" : "CHANGED") (\(compared * 2) runs against the reference), Linux and Mac hosts checked (\(compared * 2) runs)")
if !failures.isEmpty {
    print("\(failures.count) mismatches")
    exit(1)
}
