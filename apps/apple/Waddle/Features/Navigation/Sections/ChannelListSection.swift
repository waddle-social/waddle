import SwiftUI
import WaddleKit

/// The "Rooms" section on iPhone Home: loading, empty and populated states.
struct ChannelListSection: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    let channels: [Channel]
    let isSearching: Bool

    var body: some View {
        let servers = isSearching ? [] : SidebarRoomGroups(session: session).servers
        let remoteRooms = Set(servers.flatMap { $0.groups.flatMap { $0.rooms.map(\.id) } })
        let homeChannels = channels.filter { !remoteRooms.contains($0.roomJID) }
        NavigationSectionHeader(title: "Rooms", addLabel: "New room", action: createRoom)
        if homeChannels.isEmpty && servers.isEmpty && !isSearching {
            emptyContent
        }
        if !homeChannels.isEmpty && !servers.isEmpty {
            ServerHeading(domain: session.account.jid.domain, own: true)
        }
        ForEach(homeChannels) { channel in
            ChannelNavigationRow(channel: channel, style: .phone)
        }
        ForEach(servers) { server in
            ServerHeading(domain: server.domain, own: false)
            ForEach(server.groups) { group in
                SpaceCategoryTitle(name: group.title, count: group.rooms.count)
                    .padding(.horizontal, Theme.Spacing.m)
                    .navigationListRow(top: Theme.Spacing.m)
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
