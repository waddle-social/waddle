import Foundation

/// The rooms and discussions shown by the split sidebar, in directory order.
public struct SidebarRoomGroups: Sendable {
    public struct Group: Identifiable, Sendable {
        public enum ID: Hashable, Sendable {
            case space(String)
            case standalone
            /// A Space followed on another server: the server's domain and the Space's key.
            case remoteSpace(server: String, key: String)
            /// A server's rooms that no followed Space lists.
            case remoteRooms(server: String)
        }

        /// Where a group of rooms on another server sits.
        public struct Remote: Hashable, Sendable {
            public let server: String
            /// Nil for the server's rooms that no followed Space lists.
            public let spaceKey: String?
            public let name: String
            public var avatarURL: URL?
            public var bannerURL: URL?
        }

        public let space: Space?
        public let remote: Remote?
        public let rooms: [Room]
        public let activity: Activity

        init(space: Space?, remote: Remote?, rooms: [Room], activity: Activity) {
            self.space = space
            self.remote = remote
            self.rooms = rooms
            self.activity = activity
        }

        /// The Space's avatar, on this server or another.
        public var avatarURL: URL? { space?.avatarURL ?? remote?.avatarURL }
        /// The Space's banner, on this server or another.
        public var bannerURL: URL? { space?.bannerURL ?? remote?.bannerURL }

        public var id: ID {
            if let remote {
                return remote.spaceKey.map { .remoteSpace(server: remote.server, key: $0) }
                    ?? .remoteRooms(server: remote.server)
            }
            return space.map { .space($0.id) } ?? .standalone
        }
        public var title: String { remote?.name ?? space?.name ?? "Standalone rooms" }
        /// Whether the group is a real Space. Rooms of another server that no
        /// Space lists sit under the server with no heading of their own.
        public var hasTitle: Bool { remote.map { $0.spaceKey != nil } ?? true }
    }

    /// One other server and its groups: a group per followed Space, then the
    /// rooms no followed Space lists.
    public struct Server: Identifiable, Sendable {
        public let domain: String
        public let groups: [Group]

        public var id: String { domain }
        public var roomCount: Int { groups.reduce(0) { $0 + $1.rooms.count } }
    }

    /// The server a one-server-at-a-time sidebar shows: the stored choice
    /// while that server is still listed, else the account's own server,
    /// else the first listed.
    public static func shownServer(stored: String?, domains: [String], own: String) -> String {
        if let stored, domains.contains(stored) { return stored }
        if domains.contains(own) { return own }
        return domains.first ?? own
    }

    public struct Room: Identifiable, Sendable {
        public enum SelectionAction: Equatable, Sendable {
            case open
            case openAndJoin
        }

        public let channel: Channel
        public let huddleParticipantCount: Int
        public let threads: [Thread]

        public var id: BareJID { channel.roomJID }

        @MainActor
        public func selectionAction(selected: ConversationID?, in session: SessionCoordinator) -> SelectionAction {
            guard selected != channel.conversation, session.canRequestLiveRoomCall(in: id)
            else { return .open }
            return .openAndJoin
        }
    }

    public struct Thread: Identifiable, Sendable {
        public let key: ThreadKey
        public let title: String
        public let replyCount: Int
        public let unread: Int

        public var id: ThreadKey { key }
    }

    public struct Activity: Sendable {
        public enum Badge: Equatable, Sendable {
            case mentions(Int)
            case unread(Int)
            case activity
        }

        public fileprivate(set) var unread = 0
        public fileprivate(set) var mentions = 0
        public fileprivate(set) var hasActivity = false
        public fileprivate(set) var huddleParticipantCount = 0

        public var badge: Badge? {
            if mentions > 0 { return .mentions(mentions) }
            if unread > 0 { return .unread(unread) }
            if hasActivity { return .activity }
            return nil
        }
    }

    /// The account's own server's groups.
    public let groups: [Group]
    /// The other servers the account has rooms on, by domain.
    public let servers: [Server]

    /// Unread messages on every server but `shown`, for the one-server-at-a-time
    /// view's "elsewhere" line: the account's own server counts when it is not
    /// the one shown.
    public func unreadElsewhere(shown: String, own: String) -> Int {
        let home = shown == own ? 0 : groups.reduce(0) { $0 + $1.activity.unread }
        let others = servers.filter { $0.domain != shown }
            .reduce(0) { $0 + $1.groups.reduce(0) { $0 + $1.activity.unread } }
        return home + others
    }

    /// The sidebar's label follows the selected room's space when it has one.
    @MainActor
    public static func communityName(for conversation: ConversationID?, in directory: DirectoryStore) -> String {
        let spaces = directory.spaces.filter { $0.id != Space.standaloneID }
        if let conversation, case .space(let id)? = groupID(for: conversation, in: directory),
            let space = spaces.first(where: { $0.id == id }) {
            return space.name
        }
        return spaces.min {
            $0.name.compare($1.name, options: [.caseInsensitive, .diacriticInsensitive], locale: .current) == .orderedAscending
        }?.name ?? "Waddle"
    }

    /// The group to reveal when a conversation outside the sidebar is selected.
    @MainActor
    public static func groupID(
        for conversation: ConversationID, in directory: DirectoryStore, home: BareJID? = nil,
        followed: [FollowedRemoteSpace] = []
    ) -> Group.ID? {
        guard let room = directory.channels.first(where: { $0.conversation == conversation }) else { return nil }
        if let home, let server = RemotePlacement(home: home, directory: directory).server(of: room) {
            return remoteID(of: room, server: server, followed: followed)
        }
        return groupID(for: room) { id in directory.spaces.contains { $0.id == id } }
    }

    private static func remoteID(of channel: Channel, server: String, followed: [FollowedRemoteSpace]) -> Group.ID {
        guard let space = followed.first(where: { $0.rooms.contains { $0.jid == channel.roomJID } }) else {
            return .remoteRooms(server: server)
        }
        return .remoteSpace(server: server, key: space.address.key)
    }

    private static func groupID(for channel: Channel, hasSpace: (String) -> Bool) -> Group.ID {
        guard let id = channel.spaceID, id != Space.standaloneID, hasSpace(id) else { return .standalone }
        return .space(id)
    }

    @MainActor
    public init(session: SessionCoordinator) {
        let spaces = session.directory.spaces.filter { $0.id != Space.standaloneID }
        let spaceIDs = Set(spaces.map(\.id))
        let inboxThreads = session.inbox.roomThreadEntries()
        let placement = RemotePlacement(home: session.account.jid, directory: session.directory)
        let followed = session.remoteServers.grouping
        var rooms: [Group.ID: [Room]] = [:]
        var activity: [Group.ID: Activity] = [:]
        var remoteGroups: [Group.ID: Group.Remote] = [:]
        for channel in session.directory.channels {
            let group: Group.ID
            if let server = placement.server(of: channel) {
                group = Self.remoteID(of: channel, server: server, followed: followed)
                let space = followed.first { $0.address.key == (group.remoteSpaceKey ?? "") }
                let images = space.flatMap { session.remoteServers.images[$0.address.key] }
                remoteGroups[group] = Group.Remote(
                    server: server, spaceKey: space?.address.key, name: space?.displayName ?? "Channels",
                    avatarURL: images?.avatarURL, bannerURL: images?.bannerURL)
            } else {
                group = Self.groupID(for: channel, hasSpace: spaceIDs.contains)
            }
            let people = GroupCallRoster.presenceRows(
                session.calls.listedGroupCallParticipants(in: channel.roomJID), own: session.account.jid
            ).count
            let threads = (inboxThreads[channel.roomJID] ?? []).compactMap { entry -> Thread? in
                guard let thread = entry.thread else { return nil }
                let key = ThreadKey(room: channel.roomJID, threadID: thread.id)
                let title = thread.title ?? entry.preview
                return Thread(
                    key: key, title: title.flatMap { $0.isEmpty ? nil : $0 } ?? "Untitled thread",
                    replyCount: thread.replyCount, unread: session.unread.threadCount(for: key)
                )
            }
            rooms[group, default: []].append(Room(channel: channel, huddleParticipantCount: people, threads: threads))
            var summary = activity[group, default: Activity()]
            summary.unread += session.unread.count(for: channel.conversation)
            summary.mentions += session.unread.mentionCount(for: channel.conversation)
            summary.hasActivity = summary.hasActivity || session.unread.hasRoomActivity(in: channel.conversation)
            summary.huddleParticipantCount += people
            activity[group] = summary
        }
        var groups = spaces.map { space in
            let id = Group.ID.space(space.id)
            return Group(space: space, remote: nil, rooms: rooms[id] ?? [], activity: activity[id] ?? Activity())
        }
        if let standalone = rooms[.standalone] {
            groups.append(Group(space: nil, remote: nil, rooms: standalone, activity: activity[.standalone] ?? Activity()))
        }
        self.groups = groups
        var idsByServer: [String: [Group.ID]] = [:]
        for (id, remote) in remoteGroups { idsByServer[remote.server, default: []].append(id) }
        self.servers = idsByServer.map { domain, ids in
            // Followed Spaces by name, then the rooms no Space lists.
            let ordered = ids.sorted { lhs, rhs in
                guard let a = remoteGroups[lhs], let b = remoteGroups[rhs] else { return false }
                if (a.spaceKey == nil) != (b.spaceKey == nil) { return a.spaceKey != nil }
                return a.name.compare(b.name, options: [.caseInsensitive, .diacriticInsensitive]) == .orderedAscending
            }
            let groups = ordered.map { id in
                Group(space: nil, remote: remoteGroups[id], rooms: rooms[id] ?? [], activity: activity[id] ?? Activity())
            }
            return Server(domain: domain, groups: groups)
        }
        .sorted { $0.domain < $1.domain }
    }
}

private extension SidebarRoomGroups.Group.ID {
    var remoteSpaceKey: String? {
        if case let .remoteSpace(_, key) = self { return key }
        return nil
    }
}
