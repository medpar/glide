import SwiftUI

enum SidebarItem: Hashable {
    case favorites, devices
}

struct EditorRequest: Identifiable {
    let pc: PC
    let isNew: Bool
    var tab = 0
    var id: UUID { pc.id }
}

/// The main window: saved PCs as thumbnails or a list.
struct HomeView: View {
    @ObservedObject private var store = PCStore.shared
    @State private var sidebar: SidebarItem? = .devices
    @State private var selection: UUID?
    @State private var listSelection = Set<UUID>()
    @State private var search = ""
    @State private var editor: EditorRequest?
    @State private var removing: PC?
    @AppStorage("gridView") private var grid = true
    @AppStorage("showThumbnails") private var showThumbnails = true
    @AppStorage("sortByRecent") private var sortByRecent = false
    @AppStorage("savedDevicesExpanded") private var savedExpanded = true

    var body: some View {
        NavigationSplitView {
            List(selection: $sidebar) {
                Label("Favorites", systemImage: "star").tag(SidebarItem.favorites)
                Label("Devices", systemImage: "desktopcomputer").tag(SidebarItem.devices)
            }
            .navigationSplitViewColumnWidth(min: 160, ideal: 190, max: 260)
        } detail: {
            content
                .navigationTitle(sidebar == .favorites ? "Favorites" : "Devices")
                .toolbar {
                    ToolbarItemGroup(placement: .primaryAction) {
                        Picker("View", selection: $grid) {
                            Image(systemName: "square.grid.2x2").help("Show as tiles").tag(true)
                            Image(systemName: "list.bullet").help("Show as list").tag(false)
                        }
                        .pickerStyle(.segmented)
                        Menu {
                            Picker("Sort By", selection: $sortByRecent) {
                                Text("Device Name").tag(false)
                                Text("Time Last Connected").tag(true)
                            }
                            .pickerStyle(.inline)
                        } label: {
                            Label("Sort", systemImage: "arrow.up.arrow.down")
                        }
                        .help("Sort")
                        Button(action: addPC) {
                            Label("Add PC", systemImage: "plus")
                        }
                        .help("Add PC")
                        Button {
                            store.refreshStatus(of: store.pcs)
                        } label: {
                            Label("Refresh", systemImage: "arrow.clockwise")
                        }
                        .help("Check which PCs are online")
                        SettingsLink {
                            Label("Settings", systemImage: "gearshape")
                        }
                        .help("Settings")
                    }
                }
        }
        .searchable(text: $search, placement: .sidebar, prompt: "Search")
        .sheet(item: $editor) { req in
            PCEditor(pc: req.pc, isNew: req.isNew, tab: req.tab)
        }
        .confirmationDialog(removing.map { "Delete “\($0.displayName)”?" } ?? "", isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })) {
            Button("Delete", role: .destructive) {
                if let pc = removing { store.remove(pc.id) }
                removing = nil
            }
        } message: {
            Text("Its settings are removed from this Mac. You can add it again with its ID.")
        }
        .onAppear {
            store.startPolling()
            if Snapshots.selectFavorite { selection = store.pcs.first(where: \.favorite)?.id }
            if let tab = Snapshots.editorTab {
                DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
                    if let pc = store.pcs.first(where: \.favorite) ?? store.pcs.first { editor = EditorRequest(pc: pc, isNew: false, tab: tab) }
                }
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: .glideAddPC)) { _ in addPC() }
    }

    private var visible: [PC] {
        var list = store.pcs
        if sidebar == .favorites { list = list.filter(\.favorite) }
        let q = search.trimmingCharacters(in: .whitespaces).lowercased()
        if !q.isEmpty {
            let digits = PC.digits(q)
            list = list.filter {
                $0.displayName.lowercased().contains(q) || $0.hostName.lowercased().contains(q) || (!digits.isEmpty && $0.hostID.contains(digits))
            }
        }
        let byName: (PC, PC) -> Bool = { $0.displayName.localizedStandardCompare($1.displayName) == .orderedAscending }
        guard sortByRecent else { return list.sorted(by: byName) }
        return list.sorted { a, b in
            let (x, y) = (a.lastConnected ?? .distantPast, b.lastConnected ?? .distantPast)
            return x != y ? x > y : byName(a, b)
        }
    }

    @ViewBuilder private var content: some View {
        let list = visible
        if list.isEmpty {
            emptyState
        } else if grid {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if sidebar == .devices {
                        // One group, as Windows App lists saved PCs.
                        Button {
                            withAnimation(.easeOut(duration: 0.18)) { savedExpanded.toggle() }
                        } label: {
                            HStack(spacing: 6) {
                                Image(systemName: "chevron.right")
                                    .font(.system(size: 10, weight: .bold))
                                    .foregroundStyle(.secondary)
                                    .rotationEffect(.degrees(savedExpanded ? 90 : 0))
                                Text("Saved Devices").font(.system(size: 13, weight: .semibold))
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityValue(savedExpanded ? "Expanded" : "Collapsed")
                    }
                    if sidebar != .devices || savedExpanded {
                        LazyVGrid(columns: [GridItem(.adaptive(minimum: 200, maximum: 300), spacing: 20, alignment: .top)], alignment: .leading, spacing: 20) {
                            ForEach(list) { pc in
                                PCTile(pc: pc, status: status(pc), thumbnail: showThumbnails ? store.thumbnail(pc.id) : nil,
                                       selected: selection == pc.id, version: store.thumbnailVersion) { menu(for: pc) }
                                    .onTapGesture(count: 2) { connect(pc) }
                                    .simultaneousGesture(TapGesture().onEnded { selection = pc.id })
                                    .contextMenu { menu(for: pc) }
                            }
                        }
                    }
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 18)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .background(Color(nsColor: .windowBackgroundColor))
            .onTapGesture { selection = nil }
            .focusable()
            .focusEffectDisabled()
            .onKeyPress(.return) {
                guard let id = selection, let pc = store.pc(id) else { return .ignored }
                connect(pc)
                return .handled
            }
            .onDeleteCommand {
                if let id = selection { removing = store.pc(id) }
            }
        } else {
            Table(list, selection: $listSelection) {
                TableColumn("Name") { pc in
                    HStack(spacing: 10) {
                        Thumbnail(image: showThumbnails ? store.thumbnail(pc.id) : nil, version: store.thumbnailVersion, symbol: pc.symbol)
                            .frame(width: 40, height: 25)
                        Text(pc.displayName)
                    }
                }
                .width(min: 180, ideal: 260)
                TableColumn("ID") { pc in Text(PC.format(pc.hostID)).monospacedDigit() }
                    .width(min: 90, ideal: 110)
                TableColumn("Status") { pc in Text(status(pc).text).foregroundStyle(.secondary) }
                    .width(min: 70, ideal: 90)
                TableColumn("Last connected") { pc in
                    Text(pc.lastConnected.map { $0.formatted(.relative(presentation: .named)) } ?? "Never").foregroundStyle(.secondary)
                }
            }
            .contextMenu(forSelectionType: UUID.self) { ids in
                if let id = ids.first, let pc = store.pc(id) { menu(for: pc) }
            } primaryAction: { ids in
                if let id = ids.first, let pc = store.pc(id) { connect(pc) }
            }
            .onDeleteCommand {
                if let id = listSelection.first { removing = store.pc(id) }
            }
        }
    }

    @ViewBuilder private var emptyState: some View {
        VStack(spacing: 12) {
            if !search.isEmpty {
                Text("No Results for “\(search)”").font(.system(size: 17, weight: .semibold))
                Text("Check the spelling or try a new search.").font(.system(size: 13)).foregroundStyle(.secondary)
            } else if sidebar == .favorites && !store.pcs.isEmpty {
                Image(systemName: "star").font(.system(size: 28, weight: .light)).foregroundStyle(.tertiary)
                Text("No Favorites").font(.system(size: 17, weight: .semibold))
                Text("PCs that you pin to Favorites will appear here.").font(.system(size: 13)).foregroundStyle(.secondary)
            } else {
                Image(systemName: "desktopcomputer").font(.system(size: 34, weight: .light)).foregroundStyle(.tertiary)
                Text("No Devices").font(.system(size: 17, weight: .semibold))
                Text("Add a PC with the 9-digit ID that Glide shows on it.").font(.system(size: 13)).foregroundStyle(.secondary)
                Button("Add PC", action: addPC)
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .padding(.top, 8)
            }
        }
        .multilineTextAlignment(.center)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    @ViewBuilder private func menu(for pc: PC) -> some View {
        Button("Connect") { connect(pc) }
        if !pc.wake.isEmpty {
            Button("Wake") {
                WakeOnLAN.wake(pc)
                DispatchQueue.main.asyncAfter(deadline: .now() + 20) { store.refreshStatus(of: [pc]) }
            }
        }
        Button("Edit…") { editor = EditorRequest(pc: pc, isNew: false) }
        Divider()
        Button(pc.favorite ? "Unpin from Favorites" : "Pin to Favorites") {
            store.update(pc.id) { $0.favorite.toggle() }
        }
        Button("Duplicate") { duplicate(pc) }
        Button("Copy ID") {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(pc.hostID, forType: .string)
        }
        Button("Copy SSH Command") {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(SSH.command(for: pc), forType: .string)
        }
        Divider()
        Button("Delete…") { removing = pc }
    }

    private func status(_ pc: PC) -> PCStatus {
        if store.active.contains(pc.id) { return .connected }
        switch store.online[pc.hostID] {
        case true?: return .online
        case false?: return .offline
        case nil: return .unknown
        }
    }

    private func connect(_ pc: PC) {
        SessionController.connect(pc)
    }

    private func addPC() {
        editor = EditorRequest(pc: PC(hostID: ""), isNew: true)
    }

    /// Another entry for the same PC, for a second set of settings.
    private func duplicate(_ pc: PC) {
        var copy = pc
        copy.id = UUID()
        copy.friendlyName = "\(pc.displayName) copy"
        copy.favorite = false
        copy.lastConnected = nil
        copy.display = nil
        store.upsert(copy)
        if let secret = store.unlockSecret(pc.id) { store.setUnlockSecret(copy.id, secret) }
        selection = copy.id
    }
}

enum PCStatus {
    case unknown, online, offline, connected
    var text: String {
        switch self {
        case .unknown: " "
        case .online: "Ready to connect"
        case .offline: "Offline"
        case .connected: "Connected"
        }
    }

    /// As Windows App words it under a PC's name.
    static func lastConnected(_ date: Date?) -> String {
        date.map { "Last connected \($0.formatted(.relative(presentation: .named)))" } ?? "Never connected"
    }
}

struct Thumbnail: View {
    let image: NSImage?
    let version: Int
    var symbol = "pc"

    var body: some View {
        ZStack {
            Rectangle().fill(Color(nsColor: .quaternaryLabelColor).opacity(0.35))
            if let image {
                Image(nsImage: image).resizable().interpolation(.high).aspectRatio(contentMode: .fill)
            } else {
                Image(systemName: symbol).font(.system(size: 22, weight: .ultraLight)).foregroundStyle(.tertiary)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
        .id(version)
    }
}

struct PCTile<Actions: View>: View {
    let pc: PC
    let status: PCStatus
    let thumbnail: NSImage?
    let selected: Bool
    let version: Int
    /// The same actions as the right-click menu, behind the "…" button.
    @ViewBuilder let actions: () -> Actions
    @State private var hovering = false

    private var shape: RoundedRectangle { RoundedRectangle(cornerRadius: 10, style: .continuous) }

    var body: some View {
        Rectangle()
            .fill(Color.black)
            .aspectRatio(16 / 10, contentMode: .fit)
            // Refreshed when a new thumbnail arrives; the tile itself keeps its identity.
            .overlay { picture.id(version) }
            .overlay {
                LinearGradient(stops: [.init(color: .clear, location: 0.45), .init(color: .black.opacity(0.6), location: 1)],
                               startPoint: .top, endPoint: .bottom)
            }
            .overlay(alignment: .bottomLeading) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(pc.displayName).font(.system(size: 13, weight: .semibold)).lineLimit(1)
                    HStack(spacing: 5) {
                        if status == .online || status == .connected {
                            Circle().fill(status == .connected ? Color.accentColor : Color.green).frame(width: 6, height: 6)
                        }
                        Text(status == .unknown ? PCStatus.lastConnected(pc.lastConnected) : status.text)
                            .font(.system(size: 11)).opacity(0.85)
                    }
                }
                .foregroundStyle(.white)
                .shadow(color: .black.opacity(0.3), radius: 2, y: 1)
                .padding(.horizontal, 11)
                .padding(.bottom, 9)
            }
            .clipShape(shape)
            .overlay(
                shape.strokeBorder(selected ? Color.accentColor : Color.primary.opacity(hovering ? 0.22 : 0.1), lineWidth: selected ? 3 : 1)
            )
            .overlay(alignment: .topTrailing) {
                Menu(content: actions) {
                    Image(systemName: "ellipsis").font(.system(size: 12, weight: .semibold))
                }
                .menuStyle(.button)
                .menuIndicator(.hidden)
                .buttonStyle(.plain)
                .frame(width: 26, height: 26)
                .foregroundStyle(.white)
                .background(.black.opacity(0.35), in: Circle())
                .padding(8)
                .opacity(hovering || selected ? 1 : 0)
                .help("More")
                .accessibilityLabel("More actions")
            }
            .contentShape(Rectangle())
        .onHover { hovering = $0 }
        .animation(.easeOut(duration: 0.14), value: hovering)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }

    /// The PC's last picture, or a plain backdrop before the first session.
    @ViewBuilder private var picture: some View {
        if let thumbnail {
            Image(nsImage: thumbnail).resizable().interpolation(.high).aspectRatio(contentMode: .fill)
        } else {
            LinearGradient(colors: [Color(red: 0.45, green: 0.55, blue: 0.71), Color(red: 0.2, green: 0.26, blue: 0.44)],
                           startPoint: .topLeading, endPoint: .bottomTrailing)
                .overlay(alignment: .center) {
                    Image(systemName: pc.symbol).font(.system(size: 36, weight: .ultraLight)).foregroundStyle(.white.opacity(0.4)).offset(y: -10)
                }
        }
    }
}

extension Notification.Name {
    static let glideAddPC = Notification.Name("glideAddPC")
}
