import SwiftUI
import WaddleKit

/// The "Rooms" section on iPhone Home: loading, empty and populated states.
struct ChannelListSection: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(AppState.self) private var app
    let channels: [Channel]
    let isSearching: Bool

    var body: some View {
        let allServers = isSearching ? [] : SidebarRoomGroups(session: session).servers
        let remoteRooms = Set(allServers.flatMap { $0.groups.flatMap { $0.rooms.map(\.id) } })
        let own = session.account.jid.domain
        let domains = [own] + allServers.map(\.domain)
        let isolated = app.preferences.serversView == .isolated && !allServers.isEmpty
        let shown = SidebarRoomGroups.shownServer(stored: app.preferences.activeServer, domains: domains, own: own)
        let servers = allServers.filter { !isolated || $0.domain == shown }
        let homeChannels = channels.filter { !remoteRooms.contains($0.roomJID) && (!isolated || shown == own) }
        NavigationSectionHeader(title: "Rooms", addLabel: "New room", action: createRoom)
        if homeChannels.isEmpty && servers.isEmpty && !isSearching {
            emptyContent
        }
        if isolated {
            ServerSwitcher(domains: domains, shown: shown, own: own)
            ElsewhereLine(count: SidebarRoomGroups(session: session).unreadElsewhere(shown: shown, own: own))
        } else if !homeChannels.isEmpty && !servers.isEmpty {
            ServerHeading(domain: own, own: true)
        }
        ForEach(homeChannels) { channel in
            ChannelNavigationRow(channel: channel, style: .phone)
        }
        ForEach(servers) { server in
            if !isolated {
                ServerHeading(domain: server.domain, own: false)
            }
            ForEach(server.groups) { group in
                if group.hasTitle {
                    SpaceCategoryTitle(name: group.title, count: group.rooms.count, avatarURL: group.avatarURL)
                        .padding(.horizontal, Theme.Spacing.m)
                        .navigationListRow(top: Theme.Spacing.m)
                }
                ForEach(group.rooms) { room in
                    ChannelNavigationRow(channel: room.channel, style: .phone)
                }
            }
        }
        if !session.directory.leftRooms.isEmpty && !isSearching {
            NavigationEmptyAction(title: "Rooms you left", symbol: "arrow.uturn.backward") {
                navigation.sheet = .leftRooms
            }
        }
    }

    @ViewBuilder
    private var emptyContent: some View {
        if !session.directory.hasLoadedTopology {
            NavigationLoadingRow(title: "Loading rooms…")
        } else {
            NoRoomsView(onCreate: createRoom)
                .navigationListRow()
        }
    }

    private var createRoom: (() -> Void)? {
        guard session.canCreateRooms else { return nil }
        return { navigation.sheet = .newChannel }
    }
}

/// Empty state for a community without rooms.
struct NoRoomsView: View {
    let onCreate: (() -> Void)?

    var body: some View {
        VStack(spacing: Theme.Spacing.m) {
            EmptyStateView(
                title: "No rooms yet",
                message: onCreate == nil
                    ? "They show up here once a server owner creates one."
                    : "Rooms keep conversations together by topic. Start the first one.",
                symbol: "number"
            )
            if let onCreate {
                Button("New room", action: onCreate)
                    .buttonStyle(.huddle(.primary))
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, Theme.Spacing.l)
    }
}

/// The "Group chats" section; hidden when there are none.
struct GroupChatListSection: View {
    @Environment(NavigationModel.self) private var navigation
    let groups: [Channel]
    let style: ConversationLinkStyle

    var body: some View {
        if !groups.isEmpty {
            NavigationSectionHeader(title: "Group chats", addLabel: "New group chat") {
                navigation.sheet = .newMessage
            }
            ForEach(groups) { group in
                ChannelNavigationRow(channel: group, style: style)
            }
        }
    }
}
