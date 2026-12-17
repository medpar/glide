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
    let pcName: String

    var onCancel: () -> Void = {}
    var onPassword: (String) -> Void = { _ in }
    var onRetry: () -> Void = {}
    var onTrustNewIdentity: () -> Void = {}

    init(pcName: String) {
        self.pcName = pcName
    }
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
                    .ignoresSafeArea()
                    .transition(.opacity)
                content
                    .frame(maxWidth: 340)
                    .padding(24)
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
            Color(white: 0.08)
        }
    }

    @ViewBuilder private var content: some View {
        switch model.phase {
        case let .connecting(text):
            VStack(spacing: 18) {
                Text(model.pcName).font(.headline)
                ProgressView()
                Text(text).font(.subheadline).foregroundStyle(.secondary)
                Button("Cancel", action: model.onCancel).buttonStyle(.bordered)
            }
        case let .reconnecting(attempt, total):
            VStack(spacing: 18) {
                ProgressView()
                VStack(spacing: 4) {
                    Text("Connection to the remote PC was lost").font(.headline)
                    Text("Trying to connect again (\(attempt) of \(total))").font(.subheadline).foregroundStyle(.secondary).monospacedDigit()
                }
                .multilineTextAlignment(.center)
                Button("Cancel", action: model.onCancel).buttonStyle(.bordered)
            }
        case let .password(wrong):
            VStack(alignment: .leading, spacing: 12) {
                Text("Enter the PC's password").font(.title3.weight(.semibold))
                Text("It's set in Glide on the PC. You only need it the first time.")
                    .font(.subheadline).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                SecureField("Password", text: $password)
                    .textFieldStyle(.roundedBorder)
                    .textContentType(.password)
                    .focused($focused)
                    .submitLabel(.go)
                    .onSubmit(submit)
                    .accessibilityIdentifier("pc-password")
                Text(wrong ? "That password didn't work. Try again." : " ")
                    .font(.footnote).foregroundStyle(.red)
                HStack {
                    Button("Cancel", action: model.onCancel).buttonStyle(.bordered)
                    Spacer()
                    Button("Connect", action: submit).buttonStyle(.borderedProminent).disabled(password.isEmpty)
                }
            }
            .onAppear {
                password = ""
                DispatchQueue.main.async { focused = true }
            }
        case let .failed(error):
            VStack(spacing: 12) {
                Text(error.title).font(.title3.weight(.semibold)).multilineTextAlignment(.center)
                Text(error.detail)
                    .font(.subheadline).foregroundStyle(.secondary)
                    .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 10) {
                    Button("Close", action: model.onCancel).buttonStyle(.bordered)
                    if error.code == "host_key_mismatch" {
                        Button("Connect Anyway", action: model.onTrustNewIdentity).buttonStyle(.bordered)
                    } else {
                        Button("Reconnect", action: model.onRetry).buttonStyle(.borderedProminent)
                    }
                }
                .padding(.top, 6)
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
