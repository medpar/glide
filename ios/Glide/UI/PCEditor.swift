import SwiftUI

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
    private let original: PC
    private let isNew: Bool
    private let hasPassword: Bool

    init(request: EditorRequest) {
        _pc = State(initialValue: request.pc)
        _idText = State(initialValue: PC.format(request.pc.hostID))
        original = request.pc
        isNew = request.isNew
        hasPassword = !request.isNew && PCStore.shared.password(request.pc.id) != nil
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("PC ID") {
                        TextField("PC ID", text: $idText, prompt: Text("123 456 789"))
                            .keyboardType(.numberPad)
                            .multilineTextAlignment(.trailing)
                            .monospacedDigit()
                            .accessibilityIdentifier("pc-id")
                            .onChange(of: idText) { _, v in
                                let f = PCEditor.typing(v)
                                if f != v { idText = f }
                            }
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
        dismiss()
    }
}
