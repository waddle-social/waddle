import Foundation

public struct HomeRoom: Identifiable {
    public let channel: Channel
    private let activity: RoomActivity
    private let call: HomeActivityCard?

    public var id: BareJID { channel.roomJID }
    public var title: String { channel.name }
    public var conversation: ConversationID { channel.conversation }
    public var unread: Int { activity.unread }
    public var mentions: Int { activity.mentions }
    public var threadReplies: Int { activity.threadReplies }
    public var needsAttention: Bool { mentions > 0 || threadReplies > 0 }
    var hasActivity: Bool { needsAttention || unread > 0 || activity.isActive }
    public var lastActivity: Date? { activity.lastUpdated.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
    public var preview: String? { activity.preview }
    public var action: HomeDashboard.Action { call?.action ?? .open(conversation) }
    public var actionTitle: String { call?.actionTitle ?? "Open" }

    public var waiting: String {
        let counts = [
            HomeGreeting.count(mentions, "mention", "mentions"),
            HomeGreeting.count(threadReplies, "thread reply", "thread replies"),
        ].compactMap { $0 }
        return counts.joined(separator: " and ") + " waiting"
    }

    var kicker: String {
        let kind = channel.kind == .forum ? "Forum" : "Room"
        if unread > 0 { return "\(kind) · \(unread) unread" }
        return activity.isActive ? "\(kind) · Active" : kind
    }

    @MainActor
    static func list(in session: SessionCoordinator, calls: [ConversationID: HomeActivityCard]) -> [HomeRoom] {
        let latest = session.inbox.latestRoomEntries()
        let replies = session.unread.threadCounts.reduce(into: [BareJID: Int]()) {
            $0[$1.key.room, default: 0] += $1.value
        }
        return session.directory.channels.map { channel in
            HomeRoom(
                channel: channel, activity: RoomActivity(
                    for: channel, latest: latest[channel.roomJID], threadReplies: replies[channel.roomJID, default: 0],
                    unread: session.unread
                ), call: calls[channel.conversation]
            )
        }.sorted {
            if $0.mentions != $1.mentions { return $0.mentions > $1.mentions }
            let left = $0.unread + $0.threadReplies
            let right = $1.unread + $1.threadReplies
            if left != right { return left > right }
            if $0.activity.isActive != $1.activity.isActive { return $0.activity.isActive }
            return ($0.activity.lastUpdated ?? 0) > ($1.activity.lastUpdated ?? 0)
        }
    }
}
