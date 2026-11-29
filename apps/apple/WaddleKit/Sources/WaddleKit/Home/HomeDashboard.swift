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

    public let greeting: String
    public let kicker: String
    public let summary: String
    public let nextAction: Action
    public let nextActionTitle: String
    public let roomGuidance: RoomGuidance?
    public let activity: [HomeActivityCard]
    public let liveCount: Int
    public let attention: [HomeRoom]
    public let directMessages: [HomeDirectMessage]
    public let event: HomeEvent
    public let people: HomePeople

    @MainActor
    public init(session: SessionCoordinator, now: Date, timeZone: TimeZone, locale: Locale = .current) {
        let directory = session.directory
        let rooms = HomeRoom.list(in: session)
        let currentCall = HomeActivityCard.current(in: session)
        let liveCalls = LiveCalls.list(in: session, now: now)
        let callConversations = Set(liveCalls.map(\.conversation) + [currentCall?.conversation].compactMap { $0 })
        let calls = [currentCall].compactMap { $0 } + liveCalls.map(HomeActivityCard.init)
        let activeRooms = rooms.filter {
            !$0.needsAttention && $0.hasActivity && !callConversations.contains($0.conversation)
        }
        let primaryRoom = rooms.first { $0.hasActivity && !callConversations.contains($0.conversation) }
        let primaryCall = calls.first { if case .returnToCall = $0.action { false } else { true } }

        liveCount = calls.count
        activity = calls + activeRooms.prefix(max(0, 3 - calls.count)).map(HomeActivityCard.init)
        attention = rooms.filter(\.needsAttention)
        directMessages = HomeDirectMessage.recent(in: session, excluding: callConversations)
        people = HomePeople(session: session, participants: calls.flatMap(\.people))
        event = HomeEvent.next(in: session, at: now, timeZone: timeZone, locale: locale)
        roomGuidance = directory.channels.isEmpty ? (directory.hasLoadedTopology ? .noRooms : .loading) : nil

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

        let hero = HomeGreeting(now: now, timeZone: timeZone, locale: locale, name: session.ownName)
        greeting = hero.title
        kicker = hero.kicker(around: people.around.count, inHuddle: people.huddle.count)
        let dmUnread = directory.directConversations.reduce(0) {
            $0 + session.unread.count(for: $1.conversation)
        }
        summary = hero.summary(
            mentions: rooms.reduce(0) { $0 + $1.mentions },
            unread: rooms.reduce(dmUnread) { $0 + $1.unread },
            replies: rooms.reduce(0) { $0 + $1.threadReplies },
            calls: liveCount,
            friends: people.around.count
        )
    }
}
