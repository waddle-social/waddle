import Foundation

/// A snapshot of the room directory ordered by what's happening in each room.
public struct BrowseRooms: Sendable {
    public struct Row: Identifiable, Sendable {
        public enum Action: Equatable, Sendable {
            case open
            case joinRoom
            case joinCall

            public var title: String {
                switch self {
                case .open: "Open"
                case .joinRoom, .joinCall: "Join"
                }
            }

            public func accessibilityLabel(roomName: String) -> String {
                switch self {
                case .open: "Open \(roomName)"
                case .joinRoom: "Join \(roomName)"
                case .joinCall: "Join the huddle in \(roomName)"
                }
            }
        }

        public let channel: Channel
        public let action: Action
        public let people: [GroupCallRosterRow]
        public let unread: Int
        public let mentions: Int
        public let metadata: String
        public let preview: String?
        fileprivate let lastUpdated: Int64?

        public var id: BareJID { channel.roomJID }
        public var isLive: Bool { !people.isEmpty }
    }

    public let rows: [Row]
    public let isLoading: Bool
    public let liveCount: Int

    public var countText: String {
        let rooms = rows.count == 1 ? "1 room" : "\(rows.count) rooms"
        return liveCount > 0 ? "\(rooms) · \(liveCount) live" : rooms
    }

    @MainActor
    public init(session: SessionCoordinator, currentRoom: BareJID? = nil) {
        let activity = session.inbox.latestRoomEntries()
        let directory = session.directory
        // The synthetic standalone space names the home room service, including
        // when every standalone room came from a bookmark on another server.
        let knowsHomeRoomService = directory.spaces.contains {
            $0.id == Space.standaloneID && $0.serviceJID != nil
        }
        let homeDomains = Set(directory.spaces.compactMap { $0.serviceJID?.domain } + [session.account.jid.domain])
        rows = (directory.channels + directory.leftRooms).map { channel in
            let domain = channel.roomJID.domain
            let place = knowsHomeRoomService && !homeDomains.contains(domain) ? "Room on \(domain)" : "Room"
            return Self.row(
                channel, activity: activity[channel.roomJID], currentRoom: currentRoom, place: place, session: session
            )
        }.sorted(by: Self.precedes)
        isLoading = !directory.hasLoadedTopology
        liveCount = rows.count(where: \.isLive)
    }

    @MainActor
    private static func row(
        _ channel: Channel, activity: InboxEntry?, currentRoom: BareJID?, place: String, session: SessionCoordinator
    ) -> Row {
        let room = channel.roomJID
        let joined = !channel.hasLeft && session.presence.joinedRooms.contains(room)
        let call = session.calls.groupPresence
        let participants = channel.hasLeft ? [] : session.calls.listedGroupCallParticipants(in: room)
        let people = GroupCallRoster.presenceRows(participants, own: session.account.jid) {
            session.names.displayName(of: $0)
        }
        let unread = channel.hasLeft ? 0 : session.unread.count(for: channel.conversation)
        let mentions = channel.hasLeft ? 0 : session.unread.mentionCount(for: channel.conversation)
        let hasActivity = !channel.hasLeft && session.unread.hasRoomActivity(in: channel.conversation)
        let latest = channel.hasLeft ? nil : activity
        let preview = (latest?.preview ?? latest?.threadTitle)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let metadata: String
        if !people.isEmpty {
            metadata = "\(call.media[room]?.video == true ? "Video" : "Voice") huddle · \(people.count) in"
        } else if room == currentRoom {
            let here = session.presence.occupants[room]?.values.count(where: { $0.availability.isOnline }) ?? 0
            metadata = "\(place) · \(here) here"
        } else if mentions > 0 {
            metadata = "\(place) · \(mentions) \(mentions == 1 ? "mention" : "mentions")"
        } else if unread > 0 {
            metadata = "\(place) · \(unread) unread"
        } else if hasActivity {
            metadata = "\(place) · active"
        } else {
            metadata = "\(place) · quiet"
        }
        let action: Row.Action =
            if !people.isEmpty {
                session.canJoinLiveRoomCall(in: room) ? .joinCall : .open
            } else {
                !channel.hasLeft && (channel.autojoin || joined) ? .open : .joinRoom
            }
        return Row(
            channel: channel,
            action: action,
            people: people,
            unread: unread,
            mentions: mentions,
            metadata: metadata,
            preview: preview.flatMap { $0.isEmpty ? nil : $0 },
            lastUpdated: latest?.lastUpdated
        )
    }

    private static func precedes(_ lhs: Row, _ rhs: Row) -> Bool {
        if lhs.people.count != rhs.people.count { return lhs.people.count > rhs.people.count }
        if lhs.mentions != rhs.mentions { return lhs.mentions > rhs.mentions }
        if lhs.unread != rhs.unread { return lhs.unread > rhs.unread }
        if lhs.lastUpdated != rhs.lastUpdated { return (lhs.lastUpdated ?? .min) > (rhs.lastUpdated ?? .min) }
        let order = lhs.channel.name.compare(rhs.channel.name, options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
        if order != .orderedSame { return order == .orderedAscending }
        return lhs.id.description < rhs.id.description
    }
}
