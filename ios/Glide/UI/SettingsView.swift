import GlideCore
import SwiftUI

/// How sessions start: input mode, desktop size, sound, clipboard and connection.
struct SettingsView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var inputMode = Prefs.inputMode
    @State private var desktopSize = Prefs.desktopSize
    @State private var haptics = Prefs.haptics
    @State private var sound = Prefs.sound
    @State private var clipboard = Prefs.clipboard
    @State private var deviceName = Prefs.deviceName
    @State private var hevc = Prefs.preferHEVC
    @State private var direct = Prefs.allowDirect
    @State private var relay = UserDefaults.standard.string(forKey: "relay") ?? ""

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Picker("Input mode", selection: $inputMode) {
                        ForEach(InputMode.allCases) { Text($0.title).tag($0) }
                    }
                    .onChange(of: inputMode) { _, v in Prefs.inputMode = v }
                    Picker("Resolution", selection: $desktopSize) {
                        ForEach(DesktopSize.allCases) { Text($0.title).tag($0) }
                    }
                    .onChange(of: desktopSize) { _, v in Prefs.desktopSize = v }
                    Toggle("Haptic feedback", isOn: $haptics)
                        .onChange(of: haptics) { _, v in Prefs.haptics = v }
                } footer: {
                    Text(inputMode == .trackpad
                         ? "Move the pointer with one finger. Tap to click, tap with two fingers to right-click, tap and then drag to drag."
                         : "Tap where you want to click. Touch and hold to right-click.")
                }
                Section {
                    Picker("Play sound", selection: $sound) {
                        ForEach(SoundMode.allCases) { Text($0.title).tag($0) }
                    }
                    .onChange(of: sound) { _, v in Prefs.sound = v }
                    Picker("Clipboard", selection: $clipboard) {
                        ForEach(ClipboardMode.allCases) { Text($0.title).tag($0) }
                    }
                    .onChange(of: clipboard) { _, v in Prefs.clipboard = v }
                }
                Section {
                    TextField("\(Device.model) name", text: $deviceName, prompt: Text(UIDevice.current.name))
                        .onChange(of: deviceName) { _, v in Prefs.deviceName = v }
                } header: {
                    Text("\(Device.model) name")
                } footer: {
                    Text("How this \(Device.model) appears in Glide on your PCs.")
                }
                Section {
                    Toggle("Use HEVC when the PC supports it", isOn: $hevc)
                        .onChange(of: hevc) { _, v in Prefs.preferHEVC = v }
                } footer: {
                    Text("HEVC keeps text sharper at the same bandwidth. Changes apply to new connections.")
                }
                Section {
                    Toggle("Allow direct connections", isOn: $direct)
                        .onChange(of: direct) { _, v in Prefs.allowDirect = v }
                    LabeledContent("Relay") {
                        TextField("Relay", text: $relay, prompt: Text(Prefs.builtInRelay.contains("relay.invalid") ? "https://glide-relay.example.workers.dev" : Prefs.builtInRelay))
                            .multilineTextAlignment(.trailing)
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .onChange(of: relay) { _, v in Prefs.relay = v.trimmingCharacters(in: .whitespaces) }
                    }
                } footer: {
                    Text("Glide connects to the PC directly when the network allows it and uses the relay otherwise.")
                }
                Section {
                    LabeledContent("Version", value: String(cString: glide_version()))
                }
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
    }
}
