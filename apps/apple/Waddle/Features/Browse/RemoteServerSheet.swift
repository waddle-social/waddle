import SwiftUI
import WaddleKit

/// Browse a server: look another server up by its domain, see its Spaces
/// and rooms, and add a channel, a Space or everything. Below, what was
/// added, each removable (web `RemoteServersSection`).
struct RemoteServerSheet: View {
    @Environment(\.dismiss) private var dismiss
    @State private var browser: RemoteServerBrowser
    @State private var removal: Removal?

    init(session: SessionCoordinator) {
        _browser = State(initialValue: RemoteServerBrowser(session: session))
    }

    /// A removal waiting for a yes.
    enum Removal: Identifiable {
        case channel(BareJID, name: String)
        case space(RemoteSpaceAddress, name: String)
        case server(String)

        var id: String {
            switch self {
            case let .channel(room, _): "channel:\(room)"
            case let .space(space, _): "space:\(space.key)"
            case let .server(domain): "server:\(domain)"
            }
        }

        var title: String {
            switch self {
            case let .channel(_, name): "Remove \(name)?"
            case let .space(_, name): "Remove the Space \(name)?"
            case let .server(domain): "Remove \(domain)?"
            }
        }

        var action: String {
            switch self {
            case .channel: "Remove channel"
            case .space: "Remove space"
            case .server: "Remove server"
            }
        }

        var message: String {
            switch self {
            case .channel: "You leave the room and its bookmark is deleted."
            case .space: "You stop following the Space, leave its rooms and delete their bookmarks."
            case .server: "You stop following its Spaces, leave its rooms and delete their bookmarks."
            }
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                lookupSection
                lookupStatus
                progressStatus
                if case let .ready(listing) = browser.lookup {
                    serverSection(listing)
                    ForEach(listing.spaces) { space in spaceSection(space) }
                    if !listing.looseRooms.isEmpty { looseRoomsSection(listing.looseRooms) }
                }
                ForEach(browser.addedServers) { server in addedSection(server) }
            }
            .huddleForm()
            .navigationTitle("Browse a server")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
            .confirmationDialog(
                removal?.title ?? "", isPresented: Binding(get: { removal != nil }, set: { if !$0 { removal = nil } }),
                titleVisibility: .visible, presenting: removal
            ) { pending in
                Button(pending.action, role: .destructive) { confirm(pending) }
            } message: { pending in
                Text(pending.message)
            }
        }
        #if os(macOS)
        .frame(minWidth: 480, idealWidth: 540, minHeight: 520)
        #endif
    }

    // MARK: - Lookup

    private var lookupSection: some View {
        Section {
            HStack(spacing: Theme.Spacing.s) {
                TextField("waddle.social", text: Bindable(browser).domain)
                    .huddleText(Theme.Typography.body)
                    .autocorrectionDisabled()
                    #if os(iOS)
                    .textInputAutocapitalization(.never)
                    .keyboardType(.URL)
                    #endif
                    .submitLabel(.search)
                    .onSubmit(browse)
                    .accessibilityLabel("Server address")
                Button("Browse", action: browse)
                    .buttonStyle(.huddle(.primary, size: .small))
                    .disabled(isLookingUp || browser.domain.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        } header: {
            FormSectionHeader("Server")
        } footer: {
            FormSectionFooter("Type another server's address to see its Spaces and rooms.")
        }
    }

    private var isLookingUp: Bool {
        if case .working = browser.lookup { return true }
        return false
    }

    @ViewBuilder
    private var lookupStatus: some View {
        switch browser.lookup {
        case .idle, .ready:
            EmptyView()
        case .invalid:
            Section { notice("That isn't a server address.", detail: "Use a domain such as waddle.social.", isError: true) }
        case .home:
            Section {
                FormSectionFooter("That is your own server. You'll find its rooms and Spaces with your own.")
            }
        case let .working(domain):
            Section {
                Label {
                    Text("Asking \(domain)…")
                } icon: {
                    ProgressView().controlSize(.small)
                }
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fgMuted)
            }
        case let .failed(_, failure):
            Section {
                notice(failure.title, detail: failure.detail, isError: failure.kind != .outage && failure.kind != .offline)
                if failure.canRetry {
                    Button("Try again") { Task { await browser.retry() } }
                        .buttonStyle(.huddle(size: .small))
                }
            }
        }
    }

    @ViewBuilder
    private var progressStatus: some View {
        switch browser.progress {
        case .idle:
            EmptyView()
        case .working:
            Section {
                Label {
                    Text("Working…")
                } icon: {
                    ProgressView().controlSize(.small)
                }
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fgMuted)
            }
        case let .done(text):
            Section {
                Label(text, systemImage: "checkmark.circle")
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fg)
            }
        case let .failed(failure):
            Section { notice(failure.title, detail: failure.detail, isError: true) }
        }
    }

    private func notice(_ title: String, detail: String, isError: Bool) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
            Label(title, systemImage: "exclamationmark.triangle")
                .huddleText(Theme.Typography.body)
                .foregroundStyle(isError ? Theme.Colors.dangerText : Theme.Colors.fg)
            Text(detail)
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(Theme.Colors.fgMuted)
        }
        .accessibilityElement(children: .combine)
    }

    // MARK: - What the server lists

    private func serverSection(_ listing: RemoteServerListing) -> some View {
        Section {
            HStack(spacing: Theme.Spacing.m) {
                Image(systemName: "globe")
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                    Text(listing.domain)
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.fg)
                    Text(
                        "\(plural(listing.spaces.count, "Space")) · \(plural(listing.looseRooms.count, "other room"))"
                    )
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                }
                Spacer(minLength: Theme.Spacing.s)
                Button("Add everything") { Task { await browser.addEverything(on: listing.domain) } }
                    .buttonStyle(.huddle(.primary, size: .small))
                    .disabled(browser.isAdding || listing.hasNothingToAdd)
                    .accessibilityHint("Follows every public Space and joins its rooms, and the server's other public rooms")
            }
        } footer: {
            if listing.hasNothingToAdd {
                FormSectionFooter("This server lists no Spaces or rooms you can add.")
            }
        }
    }

    private func spaceSection(_ space: RemoteSpaceListing) -> some View {
        Section {
            HStack(spacing: Theme.Spacing.m) {
                VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                    Text(space.displayName)
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.fg)
                    Text("Space · \(roomCountText(of: space))")
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                    if let summary = space.summary, !summary.isEmpty {
                        Text(summary)
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(Theme.Colors.fgMuted)
                    }
                }
                Spacer(minLength: Theme.Spacing.s)
                if browser.isAdded(space.address) {
                    addedMark
                } else {
                    Button("Add space") { Task { await browser.addSpace(space) } }
                        .buttonStyle(.huddle(size: .small))
                        .disabled(browser.isAdding)
                        .accessibilityLabel("Add the Space \(space.displayName)")
                        .accessibilityHint("Follows the Space and joins its rooms")
                }
            }
            if let rooms = space.rooms {
                ForEach(rooms) { room in roomRow(room) }
            } else {
                FormSectionFooter("The Space's rooms could not be read.")
            }
        }
    }

    private func looseRoomsSection(_ rooms: [RemoteRoomListing]) -> some View {
        Section {
            ForEach(rooms) { room in roomRow(room) }
        } header: {
            FormSectionHeader("Rooms in no Space")
        }
    }

    private func roomRow(_ room: RemoteRoomListing) -> some View {
        HStack(spacing: Theme.Spacing.m) {
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(room.title)
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fg)
                Text(room.joinable ? room.jid.description : "\(room.jid) · on another server")
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer(minLength: Theme.Spacing.s)
            if browser.isAdded(room.jid) {
                addedMark
            } else {
                Button("Add channel") { Task { await browser.addChannel(room) } }
                    .buttonStyle(.huddle(size: .small))
                    .disabled(browser.isAdding)
                    .accessibilityLabel("Add the channel \(room.title)")
            }
        }
        .padding(.leading, Theme.Spacing.m)
    }

    private var addedMark: some View {
        Label("Added", systemImage: "checkmark")
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
    }

    // MARK: - What was added

    private func addedSection(_ server: RemoteServerBrowser.AddedServer) -> some View {
        Section {
            ForEach(server.spaces) { space in
                removableRow(title: space.displayName, detail: "Space", action: "Remove space") {
                    removal = .space(space.address, name: space.displayName)
                }
            }
            ForEach(server.channels) { channel in
                removableRow(title: channel.name, detail: channel.roomJID.description, action: "Remove channel") {
                    removal = .channel(channel.roomJID, name: channel.name)
                }
            }
            FormActionButton(title: "Remove server", symbol: "trash", isDestructive: true) {
                removal = .server(server.domain)
            }
            .disabled(browser.isAdding)
        } header: {
            FormSectionHeader("Your servers · \(server.domain)")
        } footer: {
            FormSectionFooter(
                "\(plural(server.spaces.count, "Space")) · \(plural(server.roomCount, "room")). Removing leaves the rooms and deletes their bookmarks."
            )
        }
    }

    private func removableRow(title: String, detail: String, action: String, remove: @escaping () -> Void) -> some View {
        HStack(spacing: Theme.Spacing.m) {
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(title)
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fg)
                Text(detail)
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer(minLength: Theme.Spacing.s)
            Button(action, action: remove)
                .buttonStyle(.huddle(.danger, size: .small))
                .disabled(browser.isAdding)
                .accessibilityLabel("\(action) \(title)")
        }
    }

    // MARK: - Actions

    private func browse() {
        Task { await browser.browse() }
    }

    private func confirm(_ pending: Removal) {
        Task {
            switch pending {
            case let .channel(room, _): await browser.removeChannel(room)
            case let .space(space, _): await browser.removeSpace(space)
            case let .server(domain): await browser.removeServer(domain)
            }
        }
    }

    private func roomCountText(of space: RemoteSpaceListing) -> String {
        guard let rooms = space.rooms else { return "rooms unknown" }
        return plural(rooms.count, "room")
    }

    private func plural(_ number: Int, _ noun: String) -> String {
        "\(number) \(noun)\(number == 1 ? "" : "s")"
    }
}
