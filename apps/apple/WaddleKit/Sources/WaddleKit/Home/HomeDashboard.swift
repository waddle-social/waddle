import Foundation

/// The split shell's Home at one point in time. Reading it observes the
/// same stores as the sidebar, Inbox, People and Calendar.
public struct HomeDashboard {
    public enum Action: Equatable, Sendable {
        case browseRooms
        case open(ConversationID)
        case join(BareJID)
        case answer(sid: String)
        case returnToCall(ConversationID, sid: String)
    }

    public enum RoomGuidance: Equatable, Sendable {
        case loading
        case noRooms
    }

    public struct Copy {
        public let greeting: String
        public let kicker: String
        public let summary: String
    }

    private let name: String
    private let huddleHeadcount: Int
    private let summaryParts: [String]
    public let nextAction: Action
    public let nextActionTitle: String
    public let roomGuidance: RoomGuidance?
    public let activity: [HomeActivityCard]
    public let liveCount: Int
    public let attention: [HomeRoom]
    public let directMessages: [HomeDirectMessage]
    public let people: HomePeople

    @MainActor
    public init(session: SessionCoordinator, now: Date, callMediaRoster: CallMediaRoster? = nil) {
        let currentCall = HomeActivityCard.current(in: session, media: callMediaRoster)
        let liveCalls = LiveCalls.list(in: session, now: now)
        let calls = [currentCall].compactMap { $0 } + liveCalls.map(HomeActivityCard.init)
        let callConversations = Set(calls.map(\.conversation))
        let roomCalls = calls.filter { $0.conversation.isRoom }
        let rooms = HomeRoom.list(in: session, calls: Dictionary(uniqueKeysWithValues: roomCalls.map { ($0.conversation, $0) }))
        let activeRooms = rooms.filter {
            !$0.needsAttention && $0.hasActivity && !callConversations.contains($0.conversation)
        }
        let primaryRoom = rooms.first { $0.hasActivity && !callConversations.contains($0.conversation) }
        let primaryCall = calls.first { if case .returnToCall = $0.action { false } else { true } }

        liveCount = calls.count
        activity = calls + activeRooms.prefix(max(0, 3 - calls.count)).map(HomeActivityCard.init)
        attention = rooms.filter(\.needsAttention)
        let messages = HomeDirectMessage.recent(in: session, excluding: callConversations)
        directMessages = messages.rows
        people = HomePeople(session: session, participants: calls.flatMap(\.people))
        name = session.ownName
        huddleHeadcount = calls.reduce(0) { $0 + $1.huddleHeadcount }
        summaryParts = HomeGreeting.summaryParts(
            mentions: rooms.reduce(0) { $0 + $1.mentions },
            unread: rooms.reduce(messages.unread) { $0 + $1.unread },
            replies: rooms.reduce(0) { $0 + $1.threadReplies },
            calls: liveCount,
            friends: people.onlineCount
        )
        if !rooms.isEmpty {
            roomGuidance = nil
        } else if !session.directory.hasLoadedTopology {
            roomGuidance = .loading
        } else {
            roomGuidance = summaryParts.isEmpty && calls.isEmpty ? .noRooms : nil
        }

        if let primaryCall {
            nextAction = primaryCall.action
            nextActionTitle = primaryCall.heroActionTitle
        } else if let primaryRoom {
            nextAction = .open(primaryRoom.conversation)
            nextActionTitle = "Jump into \(primaryRoom.title)"
        } else {
            nextAction = .browseRooms
            nextActionTitle = "Browse rooms"
        }
    }

    public func copy(at now: Date, timeZone: TimeZone, locale: Locale) -> Copy {
        let hero = HomeGreeting(now: now, timeZone: timeZone, locale: locale, name: name)
        return Copy(
            greeting: hero.title,
            kicker: hero.kicker(around: people.around.count, inHuddle: huddleHeadcount),
            summary: hero.summary(for: summaryParts)
        )
    }
}
