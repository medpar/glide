import UIKit

/// Launch arguments for simulator tests and screenshots. Preferences come as
/// UserDefaults arguments, which aren't saved: `-relay URL`, `-inputMode touch`,
/// `-allowDirect NO`.
enum TestHooks {
    private static let args = ProcessInfo.processInfo.arguments

    private static func value(_ flag: String) -> String? {
        guard let i = args.firstIndex(of: flag), i + 1 < args.count else { return nil }
        return args[i + 1]
    }

    /// `--connect ID`: a session with that PC opens on launch.
    static let connectID = value("--connect").map(PC.digits)
    /// `--password PW`: answers the pairing of a synthetic test host.
    static let password = value("--password")
    /// `--sample-data`: made-up PCs, never saved.
    static let sampleData = args.contains("--sample-data")
    /// `--show add|edit|settings`: that sheet opens on launch.
    static let show = value("--show")
    /// `--platform windows|mac|linux`: keys for that kind of PC, whatever the host reports.
    static let platform: HostPlatform? = value("--platform").map {
        switch $0 {
        case "windows": .windows
        case "mac": .mac
        case "linux": .linux
        default: .other
        }
    }
    /// `--keyboard`: the on-screen keyboard comes up once connected.
    static let keyboard = args.contains("--keyboard")
    /// `--figures`: decode and display figures, printed every 2 seconds.
    static let figures = args.contains("--figures")
    /// `--ui-testing`: what's sent to the PC, and the clipboards it sends, can be read by UI tests.
    static let uiTesting = args.contains("--ui-testing")
    /// A lower frame rate for UI tests, which a simulator on a shared machine
    /// can't keep up with at 120 Hz while it also answers the test runner.
    static let maxFps = value("--max-fps").flatMap { Int($0) }
    /// `--fit-scale S`: the desktop asked of the PC has S pixels per point
    /// rather than the screen's own, so a shared test machine encodes and
    /// decodes a smaller picture.
    static let fitScale = value("--fit-scale").flatMap { Double($0) }.map { CGFloat($0) }

    private static var launchedOnce = false
    private static var figureTimer: Timer?
    private static weak var logView: UIView?
    private static var log: [String] = []

    static func launched() {
        guard !launchedOnce else { return }
        launchedOnce = true
        if sampleData {
            PCStore.shared.useSampleData(samplePCs, online: ["731406289": true, "482915730": false])
        }
        if let id = connectID, PC.isValid(id) {
            // Test runs play the PC's sound silently: the figures show it arriving.
            AudioPlayer.muted = true
            let pc = PCStore.shared.pcs.first { $0.hostID == id } ?? PC(hostID: id, friendlyName: "Test PC")
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { SessionViewController.open(pc) }
        }
    }

    /// Made up, like every sample in this repository.
    private static var samplePCs: [PC] {
        func pc(_ id: String, _ friendly: String, _ host: String, _ os: String, daysAgo: Double?) -> PC {
            var p = PC(hostID: id, friendlyName: friendly)
            p.hostName = host
            p.hostOS = os
            p.lastConnected = daysAgo.map { Date().addingTimeInterval(-$0 * 86_400) }
            return p
        }
        return [
            pc("731406289", "", "DESKTOP-STUDIO", "Windows 11 Pro", daysAgo: 0.2),
            pc("482915730", "Work laptop", "", "macOS 15.2", daysAgo: 3),
            pc("905112874", "Lab PC", "", "Ubuntu 24.04", daysAgo: nil),
        ]
    }

    static func attach(_ vc: SessionViewController) {
        guard uiTesting else { return }
        let v = UIView(frame: CGRect(x: 0, y: 0, width: 2, height: 2))
        v.isAccessibilityElement = true
        v.accessibilityIdentifier = "input-log"
        v.accessibilityLabel = "Input log"
        v.alpha = 0.02
        v.isUserInteractionEnabled = false
        vc.view.addSubview(v)
        logView = v
        log = []
    }

    /// Notes what went to the PC or came from it, for UI tests.
    static func record(_ entry: @autoclosure () -> String) {
        guard uiTesting else { return }
        log.append(entry())
        if log.count > 40 { log.removeFirst(log.count - 40) }
        logView?.accessibilityValue = log.joined(separator: ", ")
    }

    static func connected(_ vc: SessionViewController) {
        record("connected")
        if keyboard { vc.setKeyboard(true) }
        guard figures, figureTimer == nil else { return }
        _ = vc.takeFigures()
        figureTimer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak vc] t in
            guard let vc else {
                t.invalidate()
                figureTimer = nil
                return
            }
            print("FIGURES \(vc.takeFigures())")
            fflush(stdout)
        }
    }
}
