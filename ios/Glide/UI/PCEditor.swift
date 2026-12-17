import SwiftUI
import UIKit

struct EditorRequest: Identifiable {
    let id = UUID()
    var pc: PC
    let isNew: Bool
}

/// Adds a PC by its ID, or changes one: its name and the password set in Glide on it.
struct PCEditor: View {
    @Environment(\.dismiss) private var dismiss
    @ObservedObject private var store = PCStore.shared
    @State private var pc: PC
    @State private var idText: String
    @State private var password = ""
    @State private var signIn = ""
    private let original: PC
    private let isNew: Bool
    private let hasPassword: Bool
    private let hasSignIn: Bool

    init(request: EditorRequest) {
        _pc = State(initialValue: request.pc)
        _idText = State(initialValue: PC.format(request.pc.hostID))
        original = request.pc
        isNew = request.isNew
        hasPassword = !request.isNew && PCStore.shared.password(request.pc.id) != nil
        hasSignIn = !request.isNew && PCStore.shared.unlockSecret(request.pc.id) != nil
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("PC ID") {
                        PCIDField(text: $idText)
                    }
                } footer: {
                    if let dup = duplicate {
                        Text("Already added as “\(dup.displayName)”.")
                    } else {
                        Text("The 9-digit ID shown in Glide on the PC.")
                    }
                }
                Section {
                    LabeledContent("Friendly name") {
                        TextField("Friendly name", text: $pc.friendlyName, prompt: Text(pc.hostName.isEmpty ? "Optional" : pc.hostName))
                            .multilineTextAlignment(.trailing)
                            .textInputAutocapitalization(.words)
                            .accessibilityIdentifier("friendly-name")
                    }
                    LabeledContent("Password") {
                        SecureField("Password", text: $password, prompt: Text(hasPassword ? "Saved" : "Optional"))
                            .multilineTextAlignment(.trailing)
                            .accessibilityIdentifier("password")
                    }
                } footer: {
                    Text("It's set in Glide on the PC. You only need it the first time.")
                }
                // Unknown until the first connection; a Mac or Linux computer has no use for it.
                if pc.hostOS.isEmpty || pc.platform == .windows {
                    Section {
                        LabeledContent("Windows sign-in") {
                            SecureField("Windows sign-in", text: $signIn, prompt: Text(hasSignIn ? "Saved" : "Optional"))
                                .multilineTextAlignment(.trailing)
                                .accessibilityIdentifier("windows-sign-in")
                        }
                    } footer: {
                        Text("Your Windows PIN or password. Glide types it when the PC is locked.")
                    }
                }
            }
            .navigationTitle(isNew ? "Add PC" : "Edit PC")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(isNew ? "Add" : "Save", action: save)
                        .disabled(!PC.isValid(idText) || duplicate != nil)
                }
            }
        }
    }

    private var duplicate: PC? {
        let digits = PC.digits(idText)
        guard digits.count == 9 else { return nil }
        return store.duplicateHost(digits, except: pc.id)
    }

    /// Digits as they're typed or pasted, grouped like Glide shows them: "123 456 789".
    static func typing(_ s: String) -> String {
        let d = Array(PC.digits(s).prefix(9))
        return stride(from: 0, to: d.count, by: 3).map { String(d[$0..<min($0 + 3, d.count)]) }.joined(separator: " ")
    }

    /// Where the caret goes after an edit: past the `digits`-th digit of `text`.
    static func caretOffset(after digits: Int, in text: String) -> Int {
        var seen = 0
        var offset = 0
        for c in text {
            if seen == digits { break }
            if c.isNumber { seen += 1 }
            offset += 1
        }
        return offset
    }

    private func save() {
        var saved = pc
        saved.hostID = PC.digits(idText)
        saved.friendlyName = saved.friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !isNew && saved.hostID != original.hostID {
            // Another PC: nothing learnt from the old one applies.
            saved.hostName = ""
            saved.hostOS = ""
            saved.pinnedKey = nil
            saved.lastConnected = nil
            saved.display = nil
        }
        store.upsert(saved)
        if !password.isEmpty { store.setPassword(saved.id, password) }
        if !signIn.isEmpty { store.setUnlockSecret(saved.id, signIn) }
        dismiss()
    }
}

/// The PC ID, grouped "123 456 789" as it's typed. The field formats each
/// keystroke as it comes, so typing fast loses nothing (SwiftUI's own field,
/// reformatted after the fact, could drop digits).
private struct PCIDField: UIViewRepresentable {
    @Binding var text: String

    func makeUIView(context: Context) -> UITextField {
        let f = UITextField()
        f.keyboardType = .numberPad
        f.textAlignment = .right
        f.font = UIFontMetrics(forTextStyle: .body).scaledFont(for: .monospacedDigitSystemFont(ofSize: 17, weight: .regular))
        f.adjustsFontForContentSizeCategory = true
        f.placeholder = "123 456 789"
        f.accessibilityIdentifier = "pc-id"
        f.accessibilityLabel = "PC ID"
        f.text = text
        f.delegate = context.coordinator
        f.setContentHuggingPriority(.defaultLow, for: .horizontal)
        f.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        return f
    }

    func updateUIView(_ f: UITextField, context: Context) {
        context.coordinator.text = $text
        if f.text != text { f.text = text }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView: UITextField, context: Context) -> CGSize? {
        CGSize(width: proposal.width ?? 160, height: uiView.intrinsicContentSize.height)
    }

    func makeCoordinator() -> Coordinator { Coordinator(text: $text) }

    final class Coordinator: NSObject, UITextFieldDelegate {
        var text: Binding<String>

        init(text: Binding<String>) { self.text = text }

        func textField(_ f: UITextField, shouldChangeCharactersIn range: NSRange, replacementString s: String) -> Bool {
            // Digits and spaces only, so characters and UTF-16 offsets agree.
            var chars = Array(f.text ?? "")
            var lo = min(range.location, chars.count)
            let hi = min(range.location + range.length, chars.count)
            // Backspace over a space takes the digit before it.
            if s.isEmpty, hi - lo == 1, chars[lo] == " ", lo > 0 { lo -= 1 }
            let digitsBefore = chars[..<lo].filter(\.isNumber).count + s.filter(\.isNumber).count
            chars.replaceSubrange(lo..<hi, with: Array(s))
            let formatted = PCEditor.typing(String(chars))
            f.text = formatted
            text.wrappedValue = formatted
            let offset = PCEditor.caretOffset(after: digitsBefore, in: formatted)
            if let p = f.position(from: f.beginningOfDocument, offset: offset) {
                f.selectedTextRange = f.textRange(from: p, to: p)
            }
            return false
        }
    }
}
