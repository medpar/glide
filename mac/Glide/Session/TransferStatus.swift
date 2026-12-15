import SwiftUI

/// What a file copy to or from the PC is doing, shown at the bottom of the session.
final class TransferStatusModel: ObservableObject {
    @Published var text: String?
    @Published var fraction: Double?
    var onCancel: (() -> Void)?
}

struct TransferStatus: View {
    @ObservedObject var model: TransferStatusModel

    var body: some View {
        VStack {
            Spacer()
            if let text = model.text {
                HStack(spacing: 10) {
                    if let f = model.fraction {
                        ProgressView(value: f).frame(width: 120)
                    }
                    Text(text).font(.system(size: 12)).lineLimit(1)
                    if let cancel = model.onCancel {
                        Button(action: cancel) {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .help("Stop")
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .background(.regularMaterial, in: Capsule())
                .padding(.bottom, 18)
                .transition(.opacity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .allowsHitTesting(model.text != nil)
        .animation(.easeOut(duration: 0.15), value: model.text != nil)
    }
}
