import AppKit
import ApplicationServices
import Carbon.HIToolbox

/// In full screen, takes ⌘ arrow keys before other apps' shortcuts (a window
/// manager's, say) see them and hands them to Glide, so they reach the PC and
/// snap its windows. Needs Accessibility access;
/// without it, those keys reach the PC only when no other app claims them.
final class ShortcutTap {
    private var filter: Filter?

    static var allowed: Bool { AXIsProcessTrusted() }

    /// Asks macOS for Accessibility access, the first time only.
    static func askOnce() {
        guard !allowed, !Prefs.askedForAccessibility else { return }
        Prefs.askedForAccessibility = true
        let prompt = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        _ = AXIsProcessTrustedWithOptions([prompt: true] as CFDictionary)
    }

    deinit { stop() }

    /// Main thread.
    func start() {
        guard filter == nil, ShortcutTap.allowed else { return }
        let filter = Filter()
        if filter.open() { self.filter = filter }
    }

    /// Main thread.
    func stop() {
        filter?.close()
        filter = nil
    }
}

/// The event tap, on a thread of its own so that a busy main thread never
/// holds up the Mac's keyboard.
private final class Filter {
    private var port: CFMachPort?
    private var runLoop: CFRunLoop?
    /// Arrow keys whose key-down was taken, so their key-up is taken too.
    private var taken: Set<Int64> = []
    private let pid = getpid()

    private static let arrows: Set<Int64> = [Int64(kVK_LeftArrow), Int64(kVK_RightArrow), Int64(kVK_UpArrow), Int64(kVK_DownArrow)]
    /// Marks the events handed to Glide, so they're never taken twice.
    private static let mark: Int64 = 0x676C_6964

    func open() -> Bool {
        let mask = CGEventMask(1 << CGEventType.keyDown.rawValue | 1 << CGEventType.keyUp.rawValue)
        // Where events enter the login session: before other apps' hot keys.
        guard let port = CGEvent.tapCreate(
            tap: .cgSessionEventTap, place: .headInsertEventTap, options: .defaultTap, eventsOfInterest: mask,
            callback: { _, type, event, info in
                guard let info else { return Unmanaged.passUnretained(event) }
                return Unmanaged<Filter>.fromOpaque(info).takeUnretainedValue().filter(type, event)
            },
            userInfo: Unmanaged.passUnretained(self).toOpaque()
        ) else { return false }
        self.port = port
        let ready = DispatchSemaphore(value: 0)
        // The thread keeps this object alive until its run loop stops.
        let thread = Thread { [self] in
            let loop = CFRunLoopGetCurrent()
            runLoop = loop
            CFRunLoopAddSource(loop, CFMachPortCreateRunLoopSource(nil, port, 0), .commonModes)
            CGEvent.tapEnable(tap: port, enable: true)
            ready.signal()
            CFRunLoopRun()
        }
        thread.name = "Glide shortcuts"
        thread.qualityOfService = .userInteractive
        thread.start()
        ready.wait()
        return true
    }

    func close() {
        guard let port else { return }
        CGEvent.tapEnable(tap: port, enable: false)
        CFMachPortInvalidate(port)
        if let runLoop { CFRunLoopStop(runLoop) }
        self.port = nil
    }

    /// On the tap's thread.
    private func filter(_ type: CGEventType, _ event: CGEvent) -> Unmanaged<CGEvent>? {
        switch type {
        case .tapDisabledByTimeout:
            if let port { CGEvent.tapEnable(tap: port, enable: true) }
        case .keyDown, .keyUp:
            let code = event.getIntegerValueField(.keyboardEventKeycode)
            guard Filter.arrows.contains(code), event.getIntegerValueField(.eventSourceUserData) != Filter.mark else { break }
            if type == .keyDown {
                guard event.flags.contains(.maskCommand) else { break }
                taken.insert(code)
            } else {
                guard taken.remove(code) != nil else { break }
            }
            // Straight to Glide, in order with its other key events.
            guard let copy = event.copy() else { break }
            copy.setIntegerValueField(.eventSourceUserData, value: Filter.mark)
            copy.postToPid(pid)
            return nil
        default:
            break
        }
        return Unmanaged.passUnretained(event)
    }
}
