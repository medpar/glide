import SwiftUI

/// Add PC / Edit PC sheet.
struct PCEditor: View {
    @Environment(\.dismiss) private var dismiss
    @State private var pc: PC
    @State private var idText: String
    @State private var signIn: String
    @State private var tab = 0
    @State private var triedSave = false
    private let isNew: Bool
    private let hadSignIn: Bool

    init(pc: PC, isNew: Bool, tab: Int = 0) {
        _pc = State(initialValue: pc)
        _tab = State(initialValue: tab)
        _idText = State(initialValue: PC.format(pc.hostID))
        let secret = isNew ? nil : PCStore.shared.unlockSecret(pc.id)
        _signIn = State(initialValue: secret ?? "")
        hadSignIn = secret != nil
        self.isNew = isNew
    }

    private var idValid: Bool { PC.isValid(idText) }
    private var duplicate: PC? { PCStore.shared.duplicateHost(PC.digits(idText), except: pc.id) }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(isNew ? "Add PC" : "Edit PC")
                .font(.system(size: 13, weight: .semibold))
                .padding([.horizontal, .top], 20)
            Form {
                TextField("PC ID:", text: $idText, prompt: Text("123 456 789"))
                    .onChange(of: idText) { _, new in
                        let digits = String(PC.digits(new).prefix(9))
                        let formatted = digits.count == 9 ? PC.format(digits) : digits
                        if formatted != new { idText = formatted }
                    }
                hint(idHint, error: triedSave && !idValid)
                SecureField("Windows sign-in:", text: $signIn, prompt: Text("Optional"))
                hint("Your Windows PIN or password. Glide types it when the PC is locked. Kept only on this Mac.")
            }
            .formStyle(.columns)
            .padding(.horizontal, 20)
            .padding(.top, 14)
            TabView(selection: $tab) {
                general.tabItem { Text("General") }.tag(0)
                display.tabItem { Text("Display") }.tag(1)
                devices.tabItem { Text("Devices & Audio") }.tag(2)
            }
            .padding([.horizontal, .top], 20)

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(isNew ? "Add" : "Save", action: save)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!idValid)
            }
            .padding(20)
        }
        .frame(width: 500)
    }

    private var general: some View {
        Form {
            TextField("Friendly name:", text: $pc.friendlyName, prompt: Text(pc.hostName.isEmpty ? "Optional" : pc.hostName))
            Toggle("Reconnect if the connection is dropped", isOn: $pc.reconnect)
            Toggle("Swap mouse buttons", isOn: $pc.swapMouseButtons)
        }
        .formStyle(.columns)
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    private var idHint: String {
        if let d = duplicate { return "Already added as “\(d.displayName)”." }
        return "The 9-digit ID shown in Glide on the PC."
    }

    private var display: some View {
        Form {
            Toggle("Start session in full screen", isOn: $pc.startFullScreen)
            Toggle("Update the session resolution on resize", isOn: Binding(
                get: { pc.resolution == .matchMac },
                set: { pc.resolution = $0 ? .matchMac : .keep }))
            hint(pc.resolution == .matchMac
                 ? "While you're connected, the PC gets a screen the size of the window and its own screen turns off."
                 : "The PC keeps its own resolution, scaled to fit the window.")
        }
        .formStyle(.columns)
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    private var devices: some View {
        Form {
            Picker("Clipboard mode:", selection: $pc.clipboard) {
                ForEach(ClipboardMode.allCases) { Text($0.title).tag($0) }
            }
            Picker("Play sound:", selection: $pc.sound) {
                ForEach(SoundMode.allCases) { Text($0.title).tag($0) }
            }
        }
        .formStyle(.columns)
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    private func hint(_ text: String, error: Bool = false) -> some View {
        Text(text)
            .font(.system(size: 11))
            .foregroundStyle(error ? Color.red : Color.secondary)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: 300, alignment: .leading)
    }

    private func save() {
        triedSave = true
        guard idValid else { return }
        let digits = PC.digits(idText)
        if digits != pc.hostID {
            // A different PC: forget the pinned identity.
            pc.pinnedKey = nil
            pc.hostName = ""
        }
        pc.hostID = digits
        pc.friendlyName = pc.friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)
        PCStore.shared.upsert(pc)
        if !signIn.isEmpty || hadSignIn {
            PCStore.shared.setUnlockSecret(pc.id, signIn.isEmpty ? nil : signIn)
        }
        dismiss()
    }
}
