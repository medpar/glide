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
                if pc.platform.hasWindowsFeatures {
                    SecureField("Windows sign-in:", text: $signIn, prompt: Text("Optional"))
                    hint("Your Windows PIN or password. Glide types it when the PC is locked. Kept only on this Mac.")
                }
            }
            .formStyle(.columns)
            .padding(.horizontal, 20)
            .padding(.top, 14)
            TabView(selection: $tab) {
                general.tabItem { Text("General") }.tag(0)
                display.tabItem { Text("Display") }.tag(1)
                devices.tabItem { Text("Devices & Audio") }.tag(2)
                foldersTab.tabItem { Text("Folders") }.tag(3)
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
            Toggle("Use all monitors", isOn: $pc.useAllMonitors)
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
            LabeledContent("Redirect:") {
                VStack(alignment: .leading, spacing: 6) {
                    Toggle("Cameras", isOn: $pc.redirectCameras)
                    Toggle("Microphone", isOn: $pc.redirectMicrophone)
                }
            }
            hint("Apps on the PC, like Teams, get “Glide Camera” and a virtual microphone. They turn this Mac's camera and microphone on only while they use them.")
        }
        .formStyle(.columns)
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    @State private var folderSelection: SharedFolder.ID?

    private var foldersTab: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle("Redirect folders", isOn: $pc.redirectFolders)
            Text("Choose the folders that you want to access in the remote session.")
                .font(.system(size: 11)).foregroundStyle(.secondary)
            Table($pc.folders, selection: $folderSelection) {
                TableColumn("Name") { $f in TextField("Name", text: $f.name).labelsHidden() }
                TableColumn("Path") { $f in Text(f.path).truncationMode(.middle).foregroundStyle(.secondary).help(f.path) }
                TableColumn("Read-only") { $f in Toggle("Read-only", isOn: $f.readOnly).labelsHidden() }
                    .width(70)
            }
            .disabled(!pc.redirectFolders)
            .accessibilityLabel("Redirected folders")
            .frame(height: 130)
            HStack(spacing: 0) {
                Button(action: addFolder) { Image(systemName: "plus").frame(width: 22, height: 18) }
                    .accessibilityLabel("Add redirected folder")
                    .help("Adds a folder to redirect")
                Button {
                    pc.folders.removeAll { $0.id == folderSelection }
                    folderSelection = nil
                } label: { Image(systemName: "minus").frame(width: 22, height: 18) }
                    .disabled(folderSelection == nil)
                    .accessibilityLabel("Remove redirected folder")
                    .help("Removes a redirected folder")
            }
            .buttonStyle(.bordered)
            .disabled(!pc.redirectFolders)
        }
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    private func addFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = true
        panel.prompt = "Add"
        guard panel.runModal() == .OK else { return }
        for url in panel.urls where !pc.folders.contains(where: { $0.path == url.path }) {
            pc.folders.append(SharedFolder(name: url.lastPathComponent, path: url.path))
        }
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
