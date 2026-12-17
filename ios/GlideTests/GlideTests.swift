import UIKit
import XCTest
@testable import Glide

final class PlatformTests: XCTestCase {
    func testPlatformFromReportedOS() {
        XCTAssertEqual(HostPlatform(os: "Windows 11 Pro"), .windows)
        XCTAssertEqual(HostPlatform(os: "macOS 15.2"), .mac)
        XCTAssertEqual(HostPlatform(os: "Ubuntu 24.04"), .linux)
        XCTAssertEqual(HostPlatform(os: "iPadOS 18.2"), .ios)
        XCTAssertEqual(HostPlatform(os: "Synthetic test host"), .other)
        XCTAssertEqual(HostPlatform(os: ""), .other)
    }

    func testIDs() {
        XCTAssertTrue(PC.isValid("731 406 289"))
        XCTAssertFalse(PC.isValid("031406289"))
        XCTAssertFalse(PC.isValid("73140628"))
        XCTAssertEqual(PCEditor.typing("731406289"), "731 406 289")
        XCTAssertEqual(PCEditor.typing("7314"), "731 4")
        XCTAssertEqual(PCEditor.typing("731-406-289-1"), "731 406 289")
        // The caret stays after the same digits once spaces come and go.
        XCTAssertEqual(PCEditor.caretOffset(after: 4, in: "731 406 289"), 5)
        XCTAssertEqual(PCEditor.caretOffset(after: 3, in: "731 4"), 3)
        XCTAssertEqual(PCEditor.caretOffset(after: 0, in: "731"), 0)
        XCTAssertEqual(PCEditor.caretOffset(after: 12, in: "731 406 289"), 11)
    }
}

final class KeyTests: XCTestCase {
    typealias O = KeyMapper.Output

    /// Spot checks; the whole table was compared with glide_core::keys::hid_to_set1.
    func testHIDToSet1() {
        XCTAssertEqual(Scancode.hid(0x04), 0x1E) // A
        XCTAssertEqual(Scancode.hid(0x1D), 0x2C) // Z
        XCTAssertEqual(Scancode.hid(0x27), 0x0B) // 0
        XCTAssertEqual(Scancode.hid(0x28), 0x1C) // Return
        XCTAssertEqual(Scancode.hid(0x45), 0x58) // F12
        XCTAssertEqual(Scancode.hid(0x4F), 0x14D) // →
        XCTAssertEqual(Scancode.hid(0x58), 0x11C) // keypad Enter
        XCTAssertEqual(Scancode.hid(0x59), 0x4F) // keypad 1
        XCTAssertEqual(Scancode.hid(0xE3), 0x15B) // left ⌘
        XCTAssertNil(Scancode.hid(0x48)) // Pause
    }

    func testUSCharacters() {
        XCTAssertEqual(Scancode.us("c")?.code, 0x2E)
        XCTAssertEqual(Scancode.us("C")?.shift, true)
        XCTAssertEqual(Scancode.us("?")?.code, 0x35)
        XCTAssertNil(Scancode.us("é"))
    }

    func testCommandShortcutsOnWindows() {
        let m = KeyMapper()
        m.platform = .windows
        XCTAssertEqual(m.press(0xE3, down: true, modifiers: .command, characters: ""), [])
        XCTAssertEqual(m.press(0x06, down: true, modifiers: .command, characters: "c"), [O.key(0x1D, true), O.key(0x2E, true)])
        XCTAssertEqual(m.press(0x06, down: false, modifiers: .command, characters: "c"), [O.key(0x2E, false)])
        XCTAssertEqual(m.press(0xE3, down: false, modifiers: [], characters: ""), [O.key(0x1D, false)])
        XCTAssertTrue(m.down.isEmpty)
    }

    func testCommandAloneIsTheWindowsKey() {
        let m = KeyMapper()
        XCTAssertEqual(m.press(0xE3, down: true, modifiers: .command, characters: ""), [])
        XCTAssertEqual(m.press(0xE3, down: false, modifiers: [], characters: ""), [O.key(0x15B, true), O.key(0x15B, false)])
    }

    func testCommandArrowsSnapWindows() {
        let m = KeyMapper()
        _ = m.press(0xE3, down: true, modifiers: .command, characters: "")
        XCTAssertEqual(m.press(0x50, down: true, modifiers: .command, characters: ""), [O.key(0x15B, true), O.key(0x14B, true)])
        XCTAssertEqual(m.press(0x50, down: false, modifiers: .command, characters: ""), [O.key(0x14B, false)])
        XCTAssertEqual(m.press(0xE3, down: false, modifiers: [], characters: ""), [O.key(0x15B, false)])
    }

    func testOptionKeys() {
        let m = KeyMapper()
        _ = m.press(0xE2, down: true, modifiers: .alternate, characters: "")
        // ⌥← moves by word: Ctrl+←.
        XCTAssertEqual(m.press(0x50, down: true, modifiers: .alternate, characters: ""),
                       [O.key(0x1D, true), O.key(0x14B, true), O.key(0x14B, false), O.key(0x1D, false)])
        XCTAssertEqual(m.press(0x50, down: false, modifiers: .alternate, characters: ""), [])
        // ⌥2 types what the Mac layout puts there, as text.
        XCTAssertEqual(m.press(0x1F, down: true, modifiers: .alternate, characters: "™"), [O.text("™")])
        XCTAssertEqual(m.press(0xE2, down: false, modifiers: [], characters: ""), [])
    }

    func testControlOptionDeleteIsCtrlAltDel() {
        let m = KeyMapper()
        XCTAssertEqual(m.press(0xE0, down: true, modifiers: .control, characters: ""), [O.key(0x1D, true)])
        _ = m.press(0xE2, down: true, modifiers: [.control, .alternate], characters: "")
        XCTAssertEqual(m.press(0x4C, down: true, modifiers: [.control, .alternate], characters: ""), [O.sas])
    }

    func testMacGetsKeysAsTheyAre() {
        let m = KeyMapper()
        m.platform = .mac
        XCTAssertEqual(m.press(0xE3, down: true, modifiers: .command, characters: ""), [O.key(0x15B, true)])
        XCTAssertEqual(m.press(0x06, down: true, modifiers: .command, characters: "c"), [O.key(0x2E, true)])
    }

    func testPasteShortcut() {
        let m = KeyMapper()
        XCTAssertEqual(m.shortcut(Scancode.v), [O.key(0x1D, true), O.key(0x2F, true), O.key(0x2F, false), O.key(0x1D, false)])
        // With ⌘ held, Ctrl stays down until ⌘ is let go, and ⌘ isn't the Windows key.
        _ = m.press(0xE3, down: true, modifiers: .command, characters: "")
        XCTAssertEqual(m.shortcut(Scancode.v), [O.key(0x1D, true), O.key(0x2F, true), O.key(0x2F, false)])
        XCTAssertEqual(m.press(0xE3, down: false, modifiers: [], characters: ""), [O.key(0x1D, false)])

        let mac = KeyMapper()
        mac.platform = .mac
        _ = mac.press(0xE3, down: true, modifiers: .command, characters: "")
        XCTAssertEqual(mac.shortcut(Scancode.v), [O.key(0x2F, true), O.key(0x2F, false)])
    }

    func testReleaseAll() {
        let m = KeyMapper()
        _ = m.press(0xE1, down: true, modifiers: .shift, characters: "")
        _ = m.press(0x04, down: true, modifiers: .shift, characters: "A")
        XCTAssertEqual(Set(m.releaseAll().map { "\($0)" }), Set([O.key(0x2A, false), O.key(0x1E, false)].map { "\($0)" }))
        XCTAssertTrue(m.down.isEmpty)
    }
}

final class FitTests: XCTestCase {
    func testPhoneFitsNativePixelsAt200Percent() {
        let portrait = FitSpec.make(points: CGSize(width: 393, height: 759), nativeScale: 3, phone: true, size: .fit, maxFps: 120)
        XCTAssertEqual(portrait, FitSpec(size: CGSize(width: 1180, height: 2278), scalePercent: 200, maxFps: 120))
        let landscape = FitSpec.make(points: CGSize(width: 734, height: 372), nativeScale: 3, phone: true, size: .fit, maxFps: 60)
        XCTAssertEqual(landscape, FitSpec(size: CGSize(width: 2202, height: 1116), scalePercent: 200, maxFps: 60))
    }

    func testLargerDesktop() {
        XCTAssertEqual(FitSpec.make(points: CGSize(width: 734, height: 372), nativeScale: 3, phone: true, size: .larger, maxFps: 60)?.scalePercent, 150)
        XCTAssertEqual(FitSpec.make(points: CGSize(width: 1376, height: 1012), nativeScale: 2, phone: false, size: .larger, maxFps: 120)?.scalePercent, 150)
    }

    func testIPadFitsLikeAMac() {
        let fit = FitSpec.make(points: CGSize(width: 1032, height: 1332), nativeScale: 2, phone: false, size: .fit, maxFps: 120)
        XCTAssertEqual(fit, FitSpec(size: CGSize(width: 2064, height: 2664), scalePercent: 200, maxFps: 120))
    }

    func testLimits() {
        // Within 3840 × 2400, with the scale lowered to match.
        let big = FitSpec.make(points: CGSize(width: 2000, height: 1500), nativeScale: 2, phone: false, size: .fit, maxFps: 60)
        XCTAssertEqual(big?.size, CGSize(width: 3200, height: 2400))
        XCTAssertEqual(big?.scalePercent, 150)
        // At least 640 × 480, and never under 100 %.
        let small = FitSpec.make(points: CGSize(width: 100, height: 80), nativeScale: 1, phone: true, size: .fit, maxFps: 60)
        XCTAssertEqual(small?.size, CGSize(width: 640, height: 512))
        XCTAssertEqual(small?.scalePercent, 100)
        XCTAssertNil(FitSpec.make(points: CGSize(width: 393, height: 759), nativeScale: 3, phone: true, size: .keep, maxFps: 60))
    }
}

final class ViewportTests: XCTestCase {
    private func viewport() -> Viewport {
        var v = Viewport()
        v.safe = CGRect(x: 0, y: 0, width: 400, height: 800)
        v.video = CGSize(width: 1200, height: 2400)
        return v
    }

    func testFitsAndMaps() {
        let v = viewport()
        XCTAssertEqual(v.frame, CGRect(x: 0, y: 0, width: 400, height: 800))
        XCTAssertEqual(v.desktop(CGPoint(x: 100, y: 200)), CGPoint(x: 0.25, y: 0.25))
        XCTAssertEqual(v.view(CGPoint(x: 0.5, y: 0.5)), CGPoint(x: 200, y: 400))
        // Whole screen pixels, one PC pixel each.
        XCTAssertEqual(v.pixels(scale: 3), CGRect(x: 0, y: 0, width: 1200, height: 2400))
    }

    func testZoomStaysWithinLimits() {
        var v = viewport()
        v.zoom(by: 2, around: CGPoint(x: 200, y: 400))
        XCTAssertEqual(v.zoom, 2, accuracy: 0.001)
        XCTAssertEqual(v.desktop(CGPoint(x: 200, y: 400)), CGPoint(x: 0.5, y: 0.5))
        v.zoom(by: 10, around: .zero)
        XCTAssertEqual(v.zoom, Viewport.maxZoom, accuracy: 0.001)
        v.pan(by: 10_000, 10_000)
        XCTAssertEqual(v.frame.origin, .zero, "the picture never leaves a gap")
        v.reset()
        XCTAssertEqual(v.zoom, 1, accuracy: 0.001)
    }

    func testKeyboardKeepsThePointerInSight() {
        var v = viewport()
        v.keyboardTop = 500
        let p = v.view(CGPoint(x: 0.5, y: 0.9))
        v.reveal(p, margin: 24)
        XCTAssertLessThanOrEqual(v.view(CGPoint(x: 0.5, y: 0.9)).y, 476.001)
        v.keyboardTop = .infinity
        XCTAssertEqual(v.frame.origin.y, 0)
    }
}

final class TouchTests: XCTestCase {
    private var actions: [TouchInput.Action] = []
    private var timers: [(work: () -> Void, cancelled: Bool)] = []

    private func input(_ mode: InputMode) -> TouchInput {
        let t = TouchInput()
        t.mode = mode
        t.emit = { [unowned self] in self.actions.append($0) }
        t.after = { [unowned self] _, work in
            let i = self.timers.count
            self.timers.append((work, false))
            return { self.timers[i].cancelled = true }
        }
        return t
    }

    private func fireTimers() {
        let due = timers
        timers = []
        for t in due where !t.cancelled { t.work() }
    }

    private func clicks(_ a: [TouchInput.Action]) -> [TouchInput.Action] {
        a.filter {
            switch $0 {
            case .click, .button: true
            default: false
            }
        }
    }

    func testTrackpadTapClicks() {
        let t = input(.trackpad)
        t.began([(1, CGPoint(x: 100, y: 100))], time: 0)
        t.ended([(1, CGPoint(x: 101, y: 100))], time: 0.1)
        XCTAssertEqual(actions, [.click(0), .haptic(.click)])
    }

    func testTrackpadMovesThePointer() {
        let t = input(.trackpad)
        t.began([(1, CGPoint(x: 100, y: 100))], time: 0)
        t.moved([(1, CGPoint(x: 102, y: 100))], time: 0.01)
        XCTAssertEqual(actions, [], "a little travel doesn't move the pointer")
        t.moved([(1, CGPoint(x: 110, y: 100))], time: 0.02)
        XCTAssertEqual(actions, [.moveBy(10, 0)])
        t.moved([(1, CGPoint(x: 112, y: 100))], time: 0.12)
        XCTAssertEqual(actions.last, .moveBy(2, 0), "slow is exact")
        t.ended([(1, CGPoint(x: 112, y: 100))], time: 0.2)
        XCTAssertEqual(clicks(actions), [])
    }

    func testTrackpadTapThenDragDrags() {
        let t = input(.trackpad)
        t.began([(1, CGPoint(x: 100, y: 100))], time: 0)
        t.ended([(1, CGPoint(x: 100, y: 100))], time: 0.1)
        t.began([(2, CGPoint(x: 105, y: 100))], time: 0.25)
        t.moved([(2, CGPoint(x: 130, y: 100))], time: 0.3)
        t.ended([(2, CGPoint(x: 130, y: 100))], time: 0.5)
        XCTAssertEqual(clicks(actions), [.click(0), .button(0, down: true), .button(0, down: false)])
    }

    func testTwoFingerTapRightClicks() {
        let t = input(.trackpad)
        t.began([(1, CGPoint(x: 100, y: 100)), (2, CGPoint(x: 150, y: 100))], time: 0)
        t.ended([(1, CGPoint(x: 100, y: 100)), (2, CGPoint(x: 150, y: 100))], time: 0.12)
        XCTAssertEqual(actions, [.click(1), .haptic(.rightClick)])
    }

    func testTwoFingersScrollAndFling() {
        let t = input(.trackpad)
        t.began([(1, CGPoint(x: 100, y: 100)), (2, CGPoint(x: 150, y: 100))], time: 0)
        t.moved([(1, CGPoint(x: 100, y: 112)), (2, CGPoint(x: 150, y: 112))], time: 0.02)
        t.moved([(1, CGPoint(x: 100, y: 132)), (2, CGPoint(x: 150, y: 132))], time: 0.04)
        t.ended([(1, CGPoint(x: 100, y: 132)), (2, CGPoint(x: 150, y: 132))], time: 0.05)
        XCTAssertEqual(actions.prefix(2), [.scroll(0, 12), .scroll(0, 20)])
        guard case let .fling(vx, vy) = actions.last else { return XCTFail("no fling: \(actions)") }
        XCTAssertEqual(vx, 0)
        XCTAssertEqual(vy, 800, accuracy: 1)
        XCTAssertEqual(clicks(actions), [])
    }

    func testPinchZooms() {
        let t = input(.touch)
        t.began([(1, CGPoint(x: 100, y: 100)), (2, CGPoint(x: 200, y: 100))], time: 0)
        t.moved([(1, CGPoint(x: 70, y: 100)), (2, CGPoint(x: 230, y: 100))], time: 0.05)
        t.ended([(1, CGPoint(x: 70, y: 100)), (2, CGPoint(x: 230, y: 100))], time: 0.1)
        XCTAssertTrue(actions.contains(.zoom(1.6, around: CGPoint(x: 150, y: 100))), "\(actions)")
        XCTAssertEqual(clicks(actions), [])
    }

    func testPinchFromCloseFingersZooms() {
        let t = input(.trackpad)
        t.began([(1, CGPoint(x: 96, y: 100)), (2, CGPoint(x: 104, y: 100))], time: 0)
        t.moved([(1, CGPoint(x: 90, y: 100)), (2, CGPoint(x: 110, y: 100))], time: 0.1)
        t.ended([(1, CGPoint(x: 90, y: 100)), (2, CGPoint(x: 110, y: 100))], time: 0.2)
        XCTAssertTrue(actions.contains(.zoom(2.5, around: CGPoint(x: 100, y: 100))), "\(actions)")
        XCTAssertEqual(clicks(actions), [])
    }

    func testTouchTapClicksWhereTouched() {
        let t = input(.touch)
        t.began([(1, CGPoint(x: 40, y: 60))], time: 0)
        t.ended([(1, CGPoint(x: 41, y: 60))], time: 0.1)
        fireTimers()
        XCTAssertEqual(actions, [.moveTo(CGPoint(x: 40, y: 60)), .click(0), .haptic(.click)])
    }

    func testTouchHoldRightClicks() {
        let t = input(.touch)
        t.began([(1, CGPoint(x: 40, y: 60))], time: 0)
        fireTimers()
        t.ended([(1, CGPoint(x: 40, y: 60))], time: 0.8)
        XCTAssertEqual(actions, [.moveTo(CGPoint(x: 40, y: 60)), .click(1), .haptic(.rightClick)])
    }

    func testTouchDragDrags() {
        let t = input(.touch)
        t.began([(1, CGPoint(x: 100, y: 100))], time: 0)
        t.moved([(1, CGPoint(x: 120, y: 100))], time: 0.05)
        t.ended([(1, CGPoint(x: 140, y: 100))], time: 0.1)
        fireTimers()
        XCTAssertEqual(actions, [
            .moveTo(CGPoint(x: 100, y: 100)), .button(0, down: true), .moveTo(CGPoint(x: 120, y: 100)),
            .moveTo(CGPoint(x: 140, y: 100)), .button(0, down: false),
        ])
    }

    func testTouchDoubleTapLandsOnTheSameSpot() {
        let t = input(.touch)
        t.began([(1, CGPoint(x: 100, y: 100))], time: 0)
        t.ended([(1, CGPoint(x: 100, y: 100))], time: 0.08)
        t.began([(2, CGPoint(x: 108, y: 104))], time: 0.2)
        t.ended([(2, CGPoint(x: 108, y: 104))], time: 0.28)
        XCTAssertEqual(actions.filter { if case .moveTo = $0 { true } else { false } },
                       [.moveTo(CGPoint(x: 100, y: 100)), .moveTo(CGPoint(x: 100, y: 100))])
    }

    func testWheelCoordinates() {
        XCTAssertEqual(SessionInput.wire(0), 0)
        XCTAssertEqual(SessionInput.wire(1), 65535)
        XCTAssertEqual(SessionInput.wire(0.5), 32768)
        XCTAssertEqual(SessionInput.wire(-1), 0)
    }
}
