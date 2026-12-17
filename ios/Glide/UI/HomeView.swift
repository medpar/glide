import SwiftUI

/// The saved PCs. Tap one to connect; swipe it to edit or delete it.
struct HomeView: View {
    @ObservedObject private var store = PCStore.shared
    @State private var editing: EditorRequest?
    @State private var showSettings = false
    @State private var removing: PC?
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        NavigationStack {
            Group {
                if store.pcs.isEmpty {
                    ContentUnavailableView {
                        Label("No Devices", systemImage: "display")
                    } description: {
                        Text("Add a PC with the 9-digit ID that Glide shows on it.")
                    } actions: {
                        Button("Add PC", action: add)
                    }
                } else {
                    list
                }
            }
            .navigationTitle("Devices")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button { showSettings = true } label: { Label("Settings", systemImage: "gearshape") }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button(action: add) { Label("Add PC", systemImage: "plus") }
                }
            }
        }
        .sheet(item: $editing) { PCEditor(request: $0) }
        .sheet(isPresented: $showSettings) { SettingsView() }
        .onAppear {
            store.startPolling()
            switch TestHooks.show {
            case "add": add()
            case "edit": editing = store.pcs.first.map { EditorRequest(pc: $0, isNew: false) }
            case "settings": showSettings = true
            default: break
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { store.startPolling() } else { store.stopPolling() }
        }
    }

    private var list: some View {
        List {
            ForEach(sorted) { pc in
                Button { SessionViewController.open(pc) } label: {
                    PCRow(pc: pc, status: status(pc))
                }
                .accessibilityIdentifier("pc-\(pc.hostID)")
                .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                    Button { removing = pc } label: { Label("Delete", systemImage: "trash") }
                        .tint(.red)
                    Button { editing = EditorRequest(pc: pc, isNew: false) } label: { Label("Edit", systemImage: "pencil") }
                }
                .contextMenu {
                    Button { SessionViewController.open(pc) } label: { Label("Connect", systemImage: "play") }
                    Button { editing = EditorRequest(pc: pc, isNew: false) } label: { Label("Edit…", systemImage: "pencil") }
                    Button { UIPasteboard.general.string = pc.hostID } label: { Label("Copy ID", systemImage: "doc.on.doc") }
                    Button(role: .destructive) { removing = pc } label: { Label("Delete…", systemImage: "trash") }
                }
                // On the row, so on an iPad the question points at the PC it's about.
                .confirmationDialog("Delete “\(pc.displayName)”?",
                                    isPresented: Binding(get: { removing?.id == pc.id }, set: { if !$0 { removing = nil } }),
                                    titleVisibility: .visible) {
                    Button("Delete", role: .destructive) {
                        store.remove(pc.id)
                        removing = nil
                    }
                } message: {
                    Text("Its settings are removed from this \(Device.model). You can add it again with its ID.")
                }
            }
        }
        .refreshable { store.refreshStatus(of: store.pcs) }
    }

    private var sorted: [PC] {
        store.pcs.sorted { $0.displayName.localizedStandardCompare($1.displayName) == .orderedAscending }
    }

    private func status(_ pc: PC) -> PCStatus {
        if store.active == pc.id { return .connected }
        switch store.online[pc.hostID] {
        case true?: return .online
        case false?: return .offline
        case nil: return .unknown
        }
    }

    private func add() {
        editing = EditorRequest(pc: PC(hostID: ""), isNew: true)
    }
}

enum PCStatus {
    case unknown, online, offline, connected
}

private struct PCRow: View {
    let pc: PC
    let status: PCStatus

    var body: some View {
        HStack(spacing: 14) {
            Image(systemName: pc.platform.symbol)
                .font(.title2)
                .foregroundStyle(status == .offline ? AnyShapeStyle(Color.secondary) : AnyShapeStyle(.tint))
                .frame(width: 36)
            VStack(alignment: .leading, spacing: 2) {
                // Concrete colours: in a button, .primary would be the tint.
                Text(pc.displayName)
                    .foregroundStyle(Color.primary)
                    .lineLimit(1)
                Text("\(PC.format(pc.hostID)) · \(detail)")
                    .font(.subheadline)
                    .foregroundStyle(Color.secondary)
                    .monospacedDigit()
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            if status == .online || status == .connected {
                Circle()
                    .fill(.green)
                    .frame(width: 8, height: 8)
                    .accessibilityHidden(true)
            }
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
    }

    private var detail: String {
        switch status {
        case .online: "Ready to connect"
        case .offline: "Offline"
        case .connected: "Connected"
        case .unknown: pc.lastConnected.map { "Last connected \($0.formatted(.relative(presentation: .named)))" } ?? "Never connected"
        }
    }
}
