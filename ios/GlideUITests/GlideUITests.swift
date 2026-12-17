import XCTest

/// Screenshots of every screen and gestures against a synthetic host. The
/// session tests need one running: they read its relay and ID from
/// TEST_RUNNER_GLIDE_TEST_RELAY and TEST_RUNNER_GLIDE_TEST_HOST_ID.
class GlideUITestCase: XCTestCase {
    override func setUp() {
        continueAfterFailure = false
        XCUIDevice.shared.orientation = .portrait
    }

    override func tearDown() {
        XCUIDevice.shared.orientation = .portrait
    }

    func shot(_ name: String) {
        let a = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        a.name = name
        a.lifetime = .keepAlways
        add(a)
    }

    func rotate(_ o: UIDeviceOrientation) {
        XCUIDevice.shared.orientation = o
        // Rotation, then the PC's new desktop.
        Thread.sleep(forTimeInterval: 2)
    }
}

final class ScreenTests: GlideUITestCase {
    private func launch(_ args: [String] = []) -> XCUIApplication {
        let app = XCUIApplication()
        app.launchArguments = ["--sample-data", "-relay", "https://relay.invalid"] + args
        app.launch()
        return app
    }

    func testHome() {
        let app = launch()
        XCTAssertTrue(app.navigationBars["Devices"].waitForExistence(timeout: 15))
        XCTAssertTrue(app.buttons["pc-731406289"].exists)
        shot("home-portrait")
        app.buttons["pc-482915730"].swipeLeft()
        XCTAssertTrue(app.buttons["Delete"].waitForExistence(timeout: 3))
        shot("home-swipe")
        app.buttons["Delete"].tap()
        XCTAssertTrue(app.staticTexts["Delete “Work laptop”?"].waitForExistence(timeout: 3))
        shot("home-delete")
        // Dismissed by tapping elsewhere.
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.9)).tap()
        XCTAssertTrue(app.buttons["pc-482915730"].waitForExistence(timeout: 3))
        rotate(.landscapeLeft)
        shot("home-landscape")
    }

    func testAddPC() {
        let app = launch(["--show", "add"])
        let id = app.textFields["pc-id"]
        XCTAssertTrue(id.waitForExistence(timeout: 15))
        id.tap()
        id.typeText("731406289")
        XCTAssertEqual(id.value as? String, "731 406 289")
        XCTAssertTrue(app.staticTexts["Already added as “DESKTOP-STUDIO”."].waitForExistence(timeout: 3))
        XCTAssertFalse(app.buttons["Add"].isEnabled)
        shot("add-duplicate")
        id.typeText(XCUIKeyboardKey.delete.rawValue)
        id.typeText("5")
        XCTAssertTrue(app.buttons["Add"].isEnabled)
        app.textFields["friendly-name"].tap()
        app.textFields["friendly-name"].typeText("Office PC")
        shot("add-portrait")
        rotate(.landscapeLeft)
        shot("add-landscape")
    }

    func testSettings() {
        let app = launch(["--show", "settings"])
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 15))
        shot("settings-portrait")
        rotate(.landscapeLeft)
        shot("settings-landscape")
    }
}

final class SessionTests: GlideUITestCase {
    private var hostID = ""
    private var relay = ""

    override func setUpWithError() throws {
        let env = ProcessInfo.processInfo.environment
        guard let id = env["GLIDE_TEST_HOST_ID"], let relay = env["GLIDE_TEST_RELAY"] else {
            throw XCTSkip("needs a synthetic host (TEST_RUNNER_GLIDE_TEST_HOST_ID, TEST_RUNNER_GLIDE_TEST_RELAY)")
        }
        hostID = id
        self.relay = relay
    }

    private func connect(_ args: [String]) -> XCUIApplication {
        let app = XCUIApplication()
        // The direct path, as at home: a local relay on a shared test machine
        // can't carry the picture fast enough for the runner to keep up.
        app.launchArguments = ["--sample-data", "--ui-testing", "--connect", hostID, "--password", "test-pw",
                               "-relay", relay, "--max-fps", "30"] + args
        app.launch()
        XCTAssertTrue(app.buttons["session-menu"].waitForExistence(timeout: 40), "no picture from the synthetic host")
        return app
    }

    /// Waits until what the app sent to the PC ends with `entries` (a regular expression).
    private func expectSent(_ app: XCUIApplication, _ entries: String, file: StaticString = #filePath, line: UInt = #line) {
        let log = app.otherElements["input-log"]
        let p = NSPredicate(format: "value MATCHES %@", "(.*, )?\(entries)")
        let e = XCTNSPredicateExpectation(predicate: p, object: log)
        if XCTWaiter().wait(for: [e], timeout: 5) != .completed {
            XCTFail("sent \(log.value ?? "nothing"), expected it to end with \(entries)", file: file, line: line)
        }
    }

    /// Waits until what the app sent or got includes `entry`.
    private func expectLogged(_ app: XCUIApplication, _ entry: String, file: StaticString = #filePath, line: UInt = #line) {
        let log = app.otherElements["input-log"]
        let e = XCTNSPredicateExpectation(predicate: NSPredicate(format: "value CONTAINS %@", entry), object: log)
        if XCTWaiter().wait(for: [e], timeout: 5) != .completed {
            XCTFail("logged \(log.value ?? "nothing"), expected \(entry)", file: file, line: line)
        }
    }

    private func menu(_ app: XCUIApplication, _ item: String) {
        app.buttons["session-menu"].tap()
        let button = app.buttons[item]
        XCTAssertTrue(button.waitForExistence(timeout: 10), "no \(item) in the session menu")
        XCTAssertFalse(app.keyboards.element.exists, "a keyboard came up with the menu")
        button.tap()
    }

    func testTrackpad() {
        let app = connect(["-inputMode", "trackpad", "--platform", "windows"])
        let screen = app.windows.firstMatch
        let middle = screen.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        middle.tap()
        expectSent(app, "click 0")
        screen.twoFingerTap()
        expectSent(app, "click 1")
        // One finger moves the pointer (drawn by the app), without clicking.
        middle.press(forDuration: 0.05, thenDragTo: screen.coordinate(withNormalizedOffset: CGVector(dx: 0.3, dy: 0.35)))
        expectSent(app, "click 1")
        shot("session-trackpad-portrait")
        screen.pinch(withScale: 2, velocity: 2)
        expectSent(app, "zoom [1-5]\\.[0-9]")
        shot("session-zoomed")
        app.buttons["session-menu"].tap()
        XCTAssertTrue(app.buttons["Zoom to Fit"].waitForExistence(timeout: 10))
        XCTAssertFalse(app.keyboards.element.exists, "a keyboard came up with the menu")
        shot("session-menu")
        app.buttons["Zoom to Fit"].tap()
        rotate(.landscapeLeft)
        shot("session-trackpad-landscape")
    }

    func testTouch() {
        let app = connect(["-inputMode", "touch", "--platform", "windows"])
        let screen = app.windows.firstMatch
        screen.coordinate(withNormalizedOffset: CGVector(dx: 0.3, dy: 0.4)).tap()
        expectSent(app, "click 0")
        screen.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).press(forDuration: 1)
        expectSent(app, "click 1")
        // Hold the drag at its end, so the square under the pointer shows pressed (red).
        screen.coordinate(withNormalizedOffset: CGVector(dx: 0.6, dy: 0.45))
            .press(forDuration: 0.05, thenDragTo: screen.coordinate(withNormalizedOffset: CGVector(dx: 0.4, dy: 0.55)),
                   withVelocity: .default, thenHoldForDuration: 0.5)
        expectSent(app, "down 0, up 0")
        shot("session-touch-portrait")
        menu(app, "Trackpad")
        menu(app, "Touch")
        rotate(.landscapeRight)
        shot("session-touch-landscape")
    }

    func testKeyboard() {
        let app = connect(["-inputMode", "touch", "--platform", "windows"])
        menu(app, "Show Keyboard")
        XCTAssertTrue(app.buttons["key-Esc"].waitForExistence(timeout: 5), "no keyboard bar")
        for k in ["h", "e", "l", "l", "o"] { app.keys[k].tap() }
        expectSent(app, "text o")
        app.buttons["key-Tab"].tap()
        expectSent(app, "key F")
        // Sticky Ctrl, then a letter: Ctrl+A.
        app.buttons["modifier-ctrl"].tap()
        app.keys["a"].tap()
        expectSent(app, "key 1E")
        app.buttons["key-Ctrl+Alt+Del"].tap()
        expectSent(app, "sas")
        shot("session-keyboard-portrait")
        rotate(.landscapeLeft)
        shot("session-keyboard-landscape")
        app.buttons["Hide Keyboard"].firstMatch.tap()
        XCTAssertTrue(app.buttons["key-Esc"].waitForNonExistence(timeout: 5))
    }

    /// Puts text on the simulator's pasteboard, which Simulator.app shares with
    /// the Mac's clipboard: runs only where GLIDE_TEST_CLIPBOARD is set (CI).
    func testClipboard() throws {
        guard ProcessInfo.processInfo.environment["GLIDE_TEST_CLIPBOARD"] != nil else {
            throw XCTSkip("puts text on the pasteboard (GLIDE_TEST_CLIPBOARD)")
        }
        UIPasteboard.general.string = "glide paste test"
        let app = connect(["--platform", "windows", "--keyboard"])
        let paste = app.buttons["Paste"]
        XCTAssertTrue(paste.waitForExistence(timeout: 5), "no Paste in the keyboard bar")
        paste.tap()
        // The text, then Ctrl+V; the synthetic PC sends the text back, changed.
        expectLogged(app, "paste")
        expectLogged(app, "key 2F")
        expectLogged(app, "clipboard text")
        shot("session-clipboard")
    }

    func testMacKeyboardBar() {
        let app = connect(["--platform", "mac", "--keyboard"])
        XCTAssertTrue(app.buttons["modifier-meta"].waitForExistence(timeout: 5))
        XCTAssertEqual(app.buttons["modifier-meta"].label, "⌘")
        XCTAssertFalse(app.buttons["key-Ctrl+Alt+Del"].exists)
        shot("session-keyboard-mac")
    }
}
