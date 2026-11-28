import Foundation

/// The rooms and discussions shown by the split sidebar, in directory order.
public struct SidebarRoomGroups: Sendable {
    public struct Group: Identifiable, Sendable {
        public enum ID: Hashable, Sendable {
            case space(String)
            case standalone
        }

        public let space: Space?
        public let rooms: [Room]
        public let activity: Activity

        public var id: ID { space.map { .space($0.id) } ?? .standalone }
        public var title: String { space?.name ?? "Standalone rooms" }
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
            guard selected != channel.conversation, session.calls.groupPresence.hasCall(in: id),
                session.canRequestGroupCall(in: id)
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

    public let groups: [Group]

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
    public static func groupID(for conversation: ConversationID, in directory: DirectoryStore) -> Group.ID? {
        guard let room = directory.channels.first(where: { $0.conversation == conversation }) else { return nil }
        return groupID(for: room) { id in directory.spaces.contains { $0.id == id } }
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
        let participants = session.calls.groupPresence.participants
        var rooms: [Group.ID: [Room]] = [:]
        var activity: [Group.ID: Activity] = [:]
        for channel in session.directory.channels {
            let group = Self.groupID(for: channel, hasSpace: spaceIDs.contains)
            let people =
                participants[channel.roomJID].map {
                    GroupCallRoster.rows(presence: $0, live: [], speaking: [], own: session.account.jid).count
                } ?? 0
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
            return Group(space: space, rooms: rooms[id] ?? [], activity: activity[id] ?? Activity())
        }
        if let standalone = rooms[.standalone] {
            groups.append(Group(space: nil, rooms: standalone, activity: activity[.standalone] ?? Activity()))
        }
        self.groups = groups
    }
}
