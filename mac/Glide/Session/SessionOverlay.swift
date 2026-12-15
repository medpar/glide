import SwiftUI

final class SessionOverlayModel: ObservableObject {
    enum Phase: Equatable {
        case connecting(String)
        case password(wrong: Bool)
        case connected
        case reconnecting(attempt: Int, of: Int)
        case failed(SessionError)
    }

    @Published var phase: Phase = .connecting("Connecting…")
    @Published var hasPicture = false
    /// The PC reported adapters it can be woken through.
    @Published var canWake = false

    var onCancel: () -> Void = {}
    var onPassword: (String) -> Void = { _ in }
    var onRetry: () -> Void = {}
    var onTrustNewIdentity: () -> Void = {}
    var onWake: () -> Void = {}
}

/// Shown over the remote screen while connecting, asking for the password,
/// reconnecting or after an error.
struct SessionOverlay: View {
    @ObservedObject var model: SessionOverlayModel
    @State private var password = ""
    @FocusState private var focused: Bool

    var body: some View {
        ZStack {
            if model.phase != .connected {
                backdrop
                    .transition(.opacity)
                content
                    .frame(maxWidth: 360)
                    .padding(32)
                    .transition(.opacity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .animation(.easeOut(duration: 0.18), value: model.phase)
        .environment(\.colorScheme, .dark)
    }

    @ViewBuilder private var backdrop: some View {
        if model.hasPicture {
            Color.black.opacity(0.62)
        } else {
            Color(white: 0.11)
        }
    }

    @ViewBuilder private var content: some View {
        switch model.phase {
        case let .connecting(text):
            VStack(spacing: 16) {
                ProgressView().controlSize(.regular)
                Text(text).font(.system(size: 13)).foregroundStyle(.secondary)
                Button("Cancel", action: model.onCancel).keyboardShortcut(.cancelAction)
            }
        case let .reconnecting(attempt, total):
            VStack(spacing: 16) {
                ProgressView().controlSize(.regular)
                VStack(spacing: 4) {
                    Text("Connection to the remote PC was lost").font(.system(size: 13, weight: .medium))
                    Text("Trying to connect again (\(attempt) of \(total))").font(.system(size: 12)).foregroundStyle(.secondary).monospacedDigit()
                }
                Button("Cancel", action: model.onCancel).keyboardShortcut(.cancelAction)
            }
        case let .password(wrong):
            VStack(alignment: .leading, spacing: 12) {
                Text("Enter the PC's password").font(.system(size: 15, weight: .semibold))
                Text("It's set in Glide on the PC. You only need it the first time.")
                    .font(.system(size: 12)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                SecureField("Password", text: $password)
                    .textFieldStyle(.roundedBorder)
                    .focused($focused)
                    .onSubmit(submit)
                Text(wrong ? "That password didn't work. Try again." : " ")
                    .font(.system(size: 12)).foregroundStyle(.red)
                HStack {
                    Spacer()
                    Button("Cancel", action: model.onCancel).keyboardShortcut(.cancelAction)
                    Button("Connect", action: submit).keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent).disabled(password.isEmpty)
                }
            }
            .frame(width: 320)
            .onAppear {
                password = ""
                DispatchQueue.main.async { focused = true }
            }
        case let .failed(error):
            VStack(spacing: 12) {
                Text(error.title).font(.system(size: 15, weight: .semibold))
                Text(error.detail)
                    .font(.system(size: 12)).foregroundStyle(.secondary)
                    .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 8) {
                    Button("Close", action: model.onCancel).keyboardShortcut(.cancelAction)
                    if error.code == "host_key_mismatch" {
                        Button("Connect Anyway", action: model.onTrustNewIdentity)
                    } else if error.code == "offline" && model.canWake {
                        Button("Reconnect", action: model.onRetry)
                        Button("Wake and Connect", action: model.onWake).keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent)
                    } else {
                        Button("Reconnect", action: model.onRetry).keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent)
                    }
                }
                .padding(.top, 4)
            }
        case .connected:
            EmptyView()
        }
    }

    private func submit() {
        guard !password.isEmpty else { return }
        model.onPassword(password)
        password = ""
        model.phase = .connecting("Pairing with the PC…")
    }
}
