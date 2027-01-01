import Foundation
import Observation

/// One opening of a meeting link on one account: reads the calendar once
/// the account is online and keeps up with the time. A screen shows
/// `state` and runs `follow()` while it is up.
@MainActor
@Observable
public final class MeetingVisit {
    public let link: MeetingLink
    /// When `state` was last looked at.
    public private(set) var now: Date

    /// Since when the calendar has been waited for. Only a read begun
    /// after this can say the meeting is not there.
    private var askedAt: Date
    @ObservationIgnored private let session: SessionCoordinator
    @ObservationIgnored private let timeZone: TimeZone
    @ObservationIgnored private let clock: () -> Date
    /// The connection the calendar was last asked for on.
    @ObservationIgnored private var askedOnConnection: Int?

    /// The meeting's room, once it said that it is archived. It stays so.
    private var archivedRoom: BareJID?

    /// How long to wait for the calendar before saying so.
    private static let patience: TimeInterval = 20
    private static let longestPause: TimeInterval = 30

    public init(
        _ link: MeetingLink, in session: SessionCoordinator, timeZone: TimeZone = .current,
        clock: @escaping () -> Date = { Date() }
    ) {
        self.link = link
        self.session = session
        self.timeZone = timeZone
        self.clock = clock
        let now = clock()
        self.now = now
        askedAt = now
    }

    public var state: MeetingState {
        guard link.eventID != nil else { return .notFound }
        if let event {
            if let room = event.workspaceRoom, room == archivedRoom { return .archived(event) }
            return MeetingState(of: event, in: session, at: now, timeZone: timeZone)
        }
        if hasAnswer { return session.events.failed ? .unavailable : .notFound }
        return now.timeIntervalSince(askedAt) < Self.patience ? .loading : .unavailable
    }

    /// False once the room's server is known to have no calls to join.
    public var offersCall: Bool {
        event?.workspaceRoom.map { !session.calls.roomsWithoutCallService.contains($0) } ?? false
    }

    /// Runs until cancelled.
    public func follow() async {
        while !Task.isCancelled {
            now = clock()
            readCalendarIfNeeded()
            if state.isOpen, let room = event?.workspaceRoom {
                // Not awaited: the screen moves on meanwhile.
                Task { [session] in await session.lookUpMeetingCalls(in: room) }
            }
            if let room = event?.workspaceRoom, room != archivedRoom {
                Task { await askWhetherArchived(room) }
            }
            let pause = link.eventID != nil && event == nil && needsCalendar
                ? 0.25
                : min(Self.longestPause, state.nextChange(in: timeZone)?.timeIntervalSince(now) ?? Self.longestPause)
            try? await Task.sleep(for: .seconds(max(pause, 0.02)))
        }
    }

    /// A read that fails is tried once more, as the next look may be
    /// `longestPause` away.
    private func askWhetherArchived(_ room: BareJID) async {
        var answer = await session.isMeetingRoomArchived(room)
        if answer == nil {
            try? await Task.sleep(for: .seconds(1))
            answer = await session.isMeetingRoomArchived(room)
        }
        if answer == true { archivedRoom = room }
    }

    /// Asks again after `unavailable`.
    public func retry() {
        now = clock()
        askedAt = now
        askedOnConnection = nil
        readCalendarIfNeeded()
    }

    // MARK: Going in

    public enum Entry: Sendable {
        case joiningCall
        case openingRoom
    }

    /// What was asked for and is on its way.
    public private(set) var entering: Entry?
    /// Why the last try did not get there.
    public private(set) var problem: MeetingProblem?
    /// Counts tries and departures: a try that is no longer the newest
    /// ends in nothing.
    @ObservationIgnored private var attempt = 0

    /// Joins the meeting's room, hands it to `show` and, for
    /// `.joiningCall`, then joins its call with the camera off. The room
    /// and the call decide who gets in, as they always do. `show` is not
    /// called when that fails, which `problem` explains, nor after
    /// `leave()`. A call that fails once the room is shown says so itself,
    /// as any room's call does.
    public func enter(_ entry: Entry, show: (ConversationID) -> Void) async {
        now = clock()
        guard entering == nil, let room = event?.workspaceRoom, entry == .openingRoom || state.isOpen else { return }
        attempt += 1
        let attempt = attempt
        entering = entry
        problem = nil
        let found = await session.enterMeetingRoom(room, joiningCall: entry == .joiningCall)
        // The person went elsewhere: they are not pulled back.
        guard attempt == self.attempt else { return }
        entering = nil
        problem = found
        guard found == nil else { return }
        show(.room(room))
        if entry == .joiningCall, !session.calls.state.isInGroupCall(in: room) {
            await session.joinGroupCall(in: room, video: false)
        }
    }

    /// The person left the meeting's screen. A join on its way is dropped
    /// for good: coming back is not asking again.
    public func leave() {
        attempt += 1
        entering = nil
    }

    private var event: CommunityEvent? { link.eventID.flatMap(session.events.event) }

    /// A read begun since the link was opened has finished.
    private var hasAnswer: Bool {
        session.events.loadedAt.map { $0 >= askedAt } ?? false
    }

    private var needsCalendar: Bool { !hasAnswer || session.events.failed }

    /// Once per connection, so a failure is tried again after a reconnect
    /// and not over and over.
    private func readCalendarIfNeeded() {
        guard link.eventID != nil, needsCalendar, event == nil || session.events.needsRefresh(at: now), session.connection == .online,
              askedOnConnection != session.connectionEpoch else { return }
        askedOnConnection = session.connectionEpoch
        // Not awaited: the time goes on, and the wait has an end.
        Task { [session, now] in await session.refreshEvents(at: now) }
    }
}
