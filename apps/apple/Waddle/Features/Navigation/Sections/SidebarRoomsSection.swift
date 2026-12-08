import SwiftUI
import WaddleKit

extension EnvironmentValues {
    @Entry var accountKey: AccountKey?
}

/// The room directory link and the space groups in the split sidebar.
struct SidebarRoomsSection: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.accountKey) private var accountKey
    @Environment(AppState.self) private var app
    let expansion: SidebarSpaceExpansion
    let searchResults: [Channel]?

    var body: some View {
        if let searchResults {
            NavigationSectionHeader(title: "Rooms")
            ForEach(searchResults) { channel in
                ChannelNavigationRow(channel: channel, style: .sidebar)
            }
        } else {
            groupedRooms
        }
    }

    @ViewBuilder
    private var groupedRooms: some View {
        let grouped = SidebarRoomGroups(session: session)
        let groups = grouped.groups
        NavigationSectionHeader(
            title: "Rooms",
            addLabel: "Create standalone room",
            action: standaloneCreation(in: groups),
            accessory: { BrowseRoomsSidebarLink() }
        )
        if !session.directory.hasLoadedTopology && groups.isEmpty && grouped.servers.isEmpty {
            NavigationLoadingRow(title: "Loading rooms…")
        } else if groups.isEmpty && grouped.servers.isEmpty {
            SidebarEmptyRoomsRow(leadingIndent: Theme.Spacing.m)
        }
        let own = session.account.jid.domain
        let domains = [own] + grouped.servers.map(\.domain)
        let isolated = app.preferences.serversView == .isolated && !grouped.servers.isEmpty
        let shown = SidebarRoomGroups.shownServer(stored: app.preferences.activeServer, domains: domains, own: own)
        if isolated {
            ServerSwitcher(domains: domains, shown: shown, own: own)
            ElsewhereLine(count: grouped.unreadElsewhere(shown: shown, own: own))
        } else if !groups.isEmpty {
            ServerHeading(domain: own, own: true)
        }
        if !isolated || shown == own {
            ForEach(groups) { group in
                SidebarSpaceSection(group: group, isExpanded: expandedBinding(group), createRoom: creation(in: group))
            }
        }
        ForEach(grouped.servers.filter { !isolated || $0.domain == shown }) { server in
            if !isolated {
                ServerHeading(domain: server.domain, own: false)
            }
            ForEach(server.groups) { group in
                SidebarSpaceSection(group: group, isExpanded: expandedBinding(group), createRoom: nil)
            }
        }
        if !session.directory.leftRooms.isEmpty {
            NavigationEmptyAction(title: "Rooms you left", symbol: "arrow.uturn.backward") {
                navigation.sheet = .leftRooms
            }
        }
    }

    private func expandedBinding(_ group: SidebarRoomGroups.Group) -> Binding<Bool> {
        Binding(
            get: { accountKey.map { expansion.isExpanded(group.id, for: $0) } ?? true },
            set: { expanded in
                if let accountKey { expansion.setExpanded(expanded, group: group.id, for: accountKey) }
            }
        )
    }

    private func standaloneCreation(in groups: [SidebarRoomGroups.Group]) -> (() -> Void)? {
        guard session.canCreateRooms, !groups.contains(where: { $0.id == .standalone }) else { return nil }
        return { navigation.sheet = .newChannel }
    }

    private func creation(in group: SidebarRoomGroups.Group) -> (() -> Void)? {
        guard session.canCreateRooms else { return nil }
        if let space = group.space {
            guard space.serviceJID != nil else { return nil }
            return { navigation.sheet = .newChannelInSpace(space) }
        }
        return { navigation.sheet = .newChannel }
    }
}

/// Reveals a room selected through search or another screen, including when
/// the directory discovers it after selection. Search can hide the grouped rows.
struct RevealSidebarRoom: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.accountKey) private var accountKey
    let expansion: SidebarSpaceExpansion

    private struct Selection: Equatable {
        let conversation: ConversationID
        let group: SidebarRoomGroups.Group.ID
    }

    private var selection: Selection? {
        guard let conversation = navigation.selection,
            let group = SidebarRoomGroups.groupID(
                for: conversation, in: session.directory, home: session.account.jid,
                followed: session.remoteServers.followed)
        else { return nil }
        return Selection(conversation: conversation, group: group)
    }

    func body(content: Content) -> some View {
        content.onChange(of: selection, initial: true) { _, selected in
            guard let selected, let accountKey else { return }
            expansion.setExpanded(true, group: selected.group, for: accountKey)
        }
    }
}
