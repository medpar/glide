import ServiceManagement
import SwiftUI

/// Settings › Sharing: what Glide Host is doing, polled every 2 s while the
/// tab is on screen.
final class SharingModel: ObservableObject {
    enum Registration { case off, on, needsApproval }

    @Published private(set) var registration: Registration
    @Published private(set) var status: SharingStatus?
    /// Status requests in a row that found no helper while sharing was on.
    @Published private(set) var unanswered = 0
    @Published var failure: String?

    private var timer: Timer?
    /// Snapshots show fixed states and never touch launchd or the helper.
    private let fixed: Bool

    init() {
        registration = SharingModel.registration(GlideHost.agent.status)
        fixed = false
    }

    init(registration: Registration, status: SharingStatus?, unanswered: Int = 0) {
        self.registration = registration
        self.status = status
        self.unanswered = unanswered
        fixed = true
    }

    private static func registration(_ s: SMAppService.Status) -> Registration {
        switch s {
        case .enabled: .on
        case .requiresApproval: .needsApproval
        default: .off
        }
    }

    func start() {
        guard !fixed, timer == nil else { return }
        refresh()
        timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak self] _ in self?.refresh() }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    private func refresh() {
        let now = Self.registration(GlideHost.agent.status)
        if now != registration { registration = now }
        guard registration == .on else {
            if status != nil { status = nil }
            unanswered = 0
            return
        }
        send(["cmd": "status"])
    }

    func setSharing(_ on: Bool) {
        guard !fixed else { return }
        do {
            if on { try GlideHost.agent.register() } else { try GlideHost.agent.unregister() }
        } catch {
            failure = error.localizedDescription
        }
        status = nil
        unanswered = 0
        refresh()
    }

    /// Sends a request; the answer is the new status, or an error for `done`
    /// (or the alert, without `done`).
    func send(_ req: [String: Any], done: ((String?) -> Void)? = nil) {
        guard !fixed else { return }
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let result = Result { try SharingStatus(GlideHost.request(req)) }
            DispatchQueue.main.async {
                guard let self else { return }
                switch result {
                case let .success(status):
                    if status != self.status { self.status = status }
                    // Glide Host built without a relay listens on the one in Settings.
                    let relay = Prefs.relay.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
                    if req["cmd"] as? String == "status", status.built_in_relay == false, Prefs.hasRelay, status.relay != relay {
                        self.send(["cmd": "set_relay", "url": relay])
                    }
                    if self.unanswered != 0 { self.unanswered = 0 }
                    done?(nil)
                case let .failure(error as GlideHost.Failure) where error.message == GlideHost.Failure.notRunning.message:
                    self.status = nil
                    self.unanswered += 1
                    done?(error.message)
                case let .failure(error):
                    if let done { done(error.localizedDescription) } else { self.failure = error.localizedDescription }
                }
            }
        }
    }
}

struct SharingSettings: View {
    @StateObject private var model: SharingModel
    @State private var settingPassword = false
    @State private var copied = false

    init(model: @autoclosure @escaping () -> SharingModel = SharingModel()) {
        _model = StateObject(wrappedValue: model())
    }

    var body: some View {
        Form {
            Section {
                Toggle("Share this Mac", isOn: Binding(get: { model.registration != .off }, set: { model.setSharing($0) }))
                if model.registration == .needsApproval {
                    LabeledContent("Allow in the Background") {
                        Button("Open Login Items…") { SMAppService.openSystemSettingsLoginItems() }
                    }
                }
            }
            if model.registration == .on {
                if let s = model.status {
                    details(s)
                } else {
                    Section {
                        LabeledContent("Status") {
                            // The helper takes a moment to start after sharing is turned on.
                            label(model.unanswered < 5 ? "Starting…" : GlideHost.Failure.notRunning.message,
                                  model.unanswered < 5 ? Color.secondary : .orange)
                        }
                    }
                }
            }
        }
        .formStyle(.grouped)
        .fixedSize(horizontal: false, vertical: true)
        // A closed Settings window lives on, without telling its views.
        .background(OnScreen { $0 ? model.start() : model.stop() })
        .onDisappear { model.stop() }
        .sheet(isPresented: $settingPassword) {
            PasswordSheet(isNew: model.status?.has_password != true) { password, done in
                model.send(["cmd": "set_password", "password": password], done: done)
            }
        }
        .alert(model.failure ?? "", isPresented: Binding(get: { model.failure != nil }, set: { if !$0 { model.failure = nil } })) {
            Button("OK") { model.failure = nil }
        }
    }

    @ViewBuilder private func details(_ s: SharingStatus) -> some View {
        Section {
            LabeledContent("This Mac's ID") {
                HStack(spacing: 8) {
                    Text(s.id).monospacedDigit().textSelection(.enabled)
                    Button(copied ? "Copied" : "Copy") { copy(s.id) }
                }
            }
            LabeledContent("Status") {
                HStack(spacing: 8) {
                    statusLabel(s)
                    if s.session != nil {
                        Button("Disconnect") { model.send(["cmd": "disconnect"]) }
                    }
                }
            }
        }
        Section {
            LabeledContent("Password") {
                Button(s.has_password ? "Change…" : "Set Password…") { settingPassword = true }
            }
            Toggle("Allow new devices to pair", isOn: Binding(get: { s.allow_new_devices }, set: { model.send(["cmd": "set_allow_new", "value": $0]) }))
        }
        if let p = s.permissions {
            Section("Permissions") {
                permission("Screen Recording", allowed: p.screen_recording, pane: "Privacy_ScreenCapture")
                permission("Accessibility", allowed: p.accessibility, pane: "Privacy_Accessibility")
            }
        }
        Section("Paired Devices") {
            if s.devices.isEmpty {
                Text("No devices yet.").foregroundStyle(.secondary)
            }
            ForEach(s.devices) { d in
                LabeledContent {
                    HStack(spacing: 8) {
                        Text(Self.used(d.last_seen)).foregroundStyle(.secondary)
                        Button("Remove") { model.send(["cmd": "forget", "key": d.key]) }
                    }
                } label: {
                    Text(d.name).lineLimit(1).truncationMode(.tail)
                }
            }
        }
    }

    /// Worded as Glide on Windows words it.
    @ViewBuilder private func statusLabel(_ s: SharingStatus) -> some View {
        if let session = s.session {
            // Device names run up to 64 characters.
            label("Connected to \(session.name)", .accentColor, oneLine: true)
                .help(session.name)
        } else if s.needsRelay && !Prefs.hasRelay {
            label("Enter your relay's address in Advanced settings", .orange)
        } else if let problem = s.problem, !problem.isEmpty {
            label(problem, .orange)
        } else if s.online {
            label(s.has_password || !s.devices.isEmpty ? "Ready for connections" : "Set a password to pair your devices", .green)
        } else {
            label("Offline, retrying…", .orange)
        }
    }

    private func label(_ text: String, _ dot: Color, oneLine: Bool = false) -> some View {
        HStack(spacing: 6) {
            Circle().fill(dot).frame(width: 8, height: 8)
            Text(text)
                .multilineTextAlignment(.trailing)
                .lineLimit(oneLine ? 1 : nil)
                .truncationMode(.tail)
        }
        // Narrow enough to stay beside "Status", Disconnect included.
        .frame(maxWidth: 274, alignment: .trailing)
    }

    @ViewBuilder private func permission(_ name: String, allowed: Bool, pane: String) -> some View {
        LabeledContent(name) {
            if allowed {
                Text("Allowed").foregroundStyle(.secondary)
            } else {
                HStack(spacing: 8) {
                    // macOS asks only once; after that, only System Settings can allow it.
                    Button("Allow…") { model.send(["cmd": "request_permissions"]) }
                    Button("Open System Settings") {
                        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") { NSWorkspace.shared.open(url) }
                    }
                }
            }
        }
    }

    private func copy(_ id: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(PC.digits(id), forType: .string)
        copied = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.4) { copied = false }
    }

    static func used(_ lastSeen: UInt64?) -> String {
        guard let t = lastSeen, t > 0 else { return "Never used" }
        let s = Date().timeIntervalSince1970 - Double(t)
        if s < 120 { return "Used just now" }
        if s < 3600 { return "Used \(Int((s / 60).rounded())) min ago" }
        if s < 86400 { return "Used \(Int((s / 3600).rounded())) h ago" }
        let days = Int((s / 86400).rounded())
        return days == 1 ? "Used yesterday" : "Used \(days) days ago"
    }
}

/// Says whether the view is on screen: in a window that is open and not
/// covered, or hidden with the app.
private struct OnScreen: NSViewRepresentable {
    let changed: (Bool) -> Void

    func makeNSView(context: Context) -> Probe { Probe(changed) }
    func updateNSView(_ view: Probe, context: Context) {}

    final class Probe: NSView {
        private let changed: (Bool) -> Void
        private var observers: [NSObjectProtocol] = []

        init(_ changed: @escaping (Bool) -> Void) {
            self.changed = changed
            super.init(frame: .zero)
        }

        required init?(coder: NSCoder) { nil }

        deinit { observers.forEach(NotificationCenter.default.removeObserver) }

        override func viewDidMoveToWindow() {
            observers.forEach(NotificationCenter.default.removeObserver)
            observers = []
            guard let window else { return changed(false) }
            for name in [NSWindow.didChangeOcclusionStateNotification, NSWindow.willCloseNotification] {
                observers.append(NotificationCenter.default.addObserver(forName: name, object: window, queue: .main) { [weak self, weak window] n in
                    self?.changed(n.name != NSWindow.willCloseNotification && window?.occlusionState.contains(.visible) == true)
                })
            }
            changed(window.occlusionState.contains(.visible))
        }
    }
}

/// Sets or changes the password devices pair with. It's never shown.
struct PasswordSheet: View {
    let isNew: Bool
    let save: (String, @escaping (String?) -> Void) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var password = ""
    @State private var verify = ""
    @State private var error: String?
    @State private var saving = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(isNew ? "Set Password" : "Change Password")
                .font(.system(size: 13, weight: .semibold))
                .padding([.horizontal, .top], 20)
            Form {
                SecureField("New password:", text: $password)
                SecureField("Verify:", text: $verify)
                    .onSubmit(submit)
                Text(error ?? "Devices ask for it once, the first time they connect.")
                    .font(.system(size: 11))
                    .foregroundStyle(error == nil ? Color.secondary : Color.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .formStyle(.columns)
            .padding(.horizontal, 20)
            .padding(.top, 14)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(isNew ? "Set Password" : "Change Password", action: submit)
                    .keyboardShortcut(.defaultAction)
                    .disabled(password.isEmpty || verify.isEmpty || saving)
            }
            .padding(20)
        }
        .frame(width: 400)
    }

    private func submit() {
        guard !password.isEmpty, !verify.isEmpty, !saving else { return }
        guard password == verify else {
            error = "The passwords don't match."
            return
        }
        guard password.trimmingCharacters(in: .whitespacesAndNewlines).count >= 6 else {
            error = "Use at least 6 characters."
            return
        }
        saving = true
        save(password) { failure in
            saving = false
            if let failure { error = failure } else { dismiss() }
        }
    }
}
