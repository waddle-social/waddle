import Foundation
import Observation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct HomeDashboardTests {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)
    private let zone = TimeZone(secondsFromGMT: 0)!

    @Test func emptyServerOffersBrowseWithNoRoomsGuidance() {
        let session = makeSession()
        let home = dashboard(session)

        #expect(home.nextAction == .browseRooms)
        #expect(home.roomGuidance == .noRooms)
        #expect(home.activity.isEmpty)
        #expect(home.attention.isEmpty)
        #expect(home.directMessages.isEmpty)
        #expect(home.event == .empty)
    }

    @Test func noRoomsGuidanceSurvivesContactAndDMActivityButWaitsForTopology() {
        let session = SessionCoordinator(account: .init(jid: jid("ana"), nick: "Ana"), port: FakePort())
        #expect(dashboard(session).roomGuidance == .loading)
        session.directory.apply(.init(spaces: [], channels: []))
        session.directory.touchDirect(jid("jo"), at: now, preview: "Hi")
        #expect(dashboard(session).roomGuidance == .noRooms)
        #expect(dashboard(session).nextAction == .browseRooms)
    }

    @Test func liveCallsComeFirstAndActiveRoomsFillTheRemainingCards() async {
        let rooms = ["Lounge", "Design", "Release", "General", "Chat", "Quiet"].map(room)
        let session = makeSession(channels: rooms)
        _ = session.presence.apply(.init(
            from: rooms[0].roomJID.with(resource: "Ana")!, kind: .available, show: nil, status: nil, hats: [],
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110]), idleSince: nil
        ))
        session.calls.groupPresence.apply(.init(
            from: rooms[0].roomJID.with(resource: "Jo")!, kind: .available,
            groupCall: .init(isPreparing: false, media: .init(audio: true, video: true))
        ))
        session.status.connection = .online
        session.unread.set(8, for: rooms[1].conversation)
        session.unread.set(4, for: rooms[4].conversation)
        session.unread.set(2, for: rooms[3].conversation)
        session.unread.liveMessage(in: rooms[2].conversation, isMine: false, mentionsMe: true)

        #expect(dashboard(session).nextAction == .open(rooms[0].conversation))
        await session.discoverGroupCallService(in: rooms[0].roomJID)
        let home = dashboard(session)
        #expect(home.activity.map(\.title) == ["Lounge", "Design", "Chat"])
        #expect(home.nextAction == .join(rooms[0].roomJID))
        #expect(home.activity.first?.endAction == nil)
    }

    @Test func attentionUsesMentionPriorityAndCountsThreadReplies() {
        let release = room("Release")
        let design = room("Design")
        let general = room("General")
        let session = makeSession(channels: [general, design, release])
        session.unread.liveMessage(in: release.conversation, isMine: false, mentionsMe: true)
        session.unread.setThread(2, for: .init(room: release.roomJID, threadID: "planning"))
        session.unread.setThread(3, for: .init(room: design.roomJID, threadID: "mockups"))
        session.unread.set(5, for: general.conversation)

        let home = dashboard(session)
        #expect(home.attention.map(\.title) == ["Release", "Design"])
        #expect(home.attention.map(\.waiting) == ["1 mention and 2 thread replies waiting", "3 thread replies waiting"])
        #expect(home.activity.map(\.title) == ["General"])
        #expect(home.nextAction == .open(release.conversation))
        #expect(home.summary == "1 mention · 6 unread messages · 5 thread replies")
    }

    @Test func recentDMsUseDirectoryOrderAndKeepACompactList() {
        let session = makeSession()
        for index in 0..<8 {
            session.directory.touchDirect(jid("peer-\(index)"), at: now.addingTimeInterval(Double(index)), preview: "\(index)")
        }
        session.unread.set(2, for: .direct(jid("peer-7")))
        let dms = dashboard(session).directMessages
        #expect(dms.map(\.id) == (2...7).reversed().map { jid("peer-\($0)") })
        #expect(dms.first?.unread == 2)
        #expect(dms.first?.preview == "7")
    }

    @Test func nextEventSkipsPastAndUndatedEventsEvenWithNoRooms() {
        let session = makeSession()
        session.events.save(.init(id: "undated", uid: "undated", title: "Undated"))
        session.events.save(.init(id: "past", uid: "past", title: "Past", start: .instant(now.addingTimeInterval(-7200))))
        #expect(dashboard(session).event == .empty)
        session.events.save(.init(id: "later", uid: "later", title: "Later", start: .instant(now.addingTimeInterval(40_000_000))))
        session.events.save(.init(id: "next", uid: "next", title: "Next", start: .instant(now.addingTimeInterval(3600))))
        guard case .scheduled(let next, _) = dashboard(session).event else {
            Issue.record("Expected the next event")
            return
        }
        #expect(next == "Next")
        session.events.remove("next")
        guard case .scheduled(let later, _) = dashboard(session).event else {
            Issue.record("Expected the later event")
            return
        }
        #expect(later == "Later")
    }

    @Test func theNextEventGivesAllDayEventsTheSamePriorityAsWebHome() {
        let session = makeSession()
        let tomorrow = CalendarDay(now, in: zone).advanced(by: 1)
        session.events.save(.init(id: "timed", uid: "timed", title: "Soon", start: .instant(now.addingTimeInterval(600))))
        session.events.save(.init(id: "all-day", uid: "all-day", title: "All day", start: .day(tomorrow)))

        guard case .scheduled(let title, _) = dashboard(session).event else {
            Issue.record("Expected a scheduled event")
            return
        }
        #expect(title == "All day")
    }

    @Test func railMovesPeopleAsTheirCallPresenceChangesAndDeduplicatesBots() {
        let rooms = ["Design", "General"].map(room)
        let session = makeSession(channels: rooms)
        for (name, show) in [("ada", nil), ("jo", "away"), ("build-bot", nil)] {
            _ = session.presence.apply(.init(
                from: jid(name).with(resource: "test")!, kind: .available, show: show, status: nil, hats: [],
                occupant: nil, idleSince: nil
            ))
        }
        session.directory.touchDirect(jid("lee"), at: now, preview: nil)
        for room in rooms {
            let ticket = session.roomBots.beginRefresh(in: room.roomJID)
            session.roomBots.replace([.init(jid: jid("build-bot"), name: "Build Bot")], in: room.roomJID, ticket: ticket)
        }
        let changes = Changes()
        let before = withObservationTracking { dashboard(session) } onChange: {
            MainActor.assumeIsolated { changes.observed = true }
        }
        #expect(before.people.around.map(\.jid) == [jid("ada")])
        session.handle(.activityChanged(jid: jid("ada"), activity: .init(general: "talking", specific: "on_the_phone")))
        #expect(changes.observed)
        let rail = dashboard(session).people
        #expect(rail.huddle.map(\.jid) == [jid("ada")])
        #expect(rail.around.isEmpty)
        #expect(rail.away.map(\.jid) == [jid("jo"), jid("lee")])
        #expect(rail.bots.map(\.displayName) == ["Build Bot"])
    }

    @MainActor
    private final class Changes {
        var observed = false
    }

    private func room(_ name: String) -> Channel {
        .init(roomJID: BareJID(parsing: "\(name.lowercased())@rooms.waddle.test")!, name: name, spaceID: "home")
    }

    @Test func knownRoomCallParticipantsAppearWithoutContactPresence() {
        let design = room("Design")
        let session = makeSession(channels: [design])
        let kim = jid("kim")
        session.calls.groupPresence.apply(.init(
            from: design.roomJID.with(resource: "Kim")!, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: kim.with(resource: "desktop"), statusCodes: []),
            groupCall: .init(isPreparing: false, media: .init(audio: true, video: false))
        ))

        let rail = dashboard(session).people
        #expect(rail.huddle.map(\.jid) == [kim])
        #expect(rail.huddle.first?.name == "Kim")
        #expect(rail.around.isEmpty)
    }

    @Test func incomingCallCanBeAnsweredOrDeclinedWithItsOwnSID() {
        let session = makeSession()
        let jo = jid("jo")
        session.calls.handle(.init(from: jo.with(resource: "phone")!, sid: "incoming", kind: .propose(.init(audio: true, video: false))))

        let home = dashboard(session)
        #expect(home.nextAction == .answer(sid: "incoming"))
        #expect(home.activity.first?.endAction?.sid == "incoming")
        #expect(home.activity.first?.endAction?.title == "Decline")
        session.calls.clear()
    }

    @Test func homeLoadsBotDeclarationsOnlyForJoinedRoomsOnceKnown() async {
        let rooms = ["Joined", "Other"].map(room)
        let port = FakePort()
        port.roomBots[rooms[0].roomJID] = [.init(jid: jid("build-bot"), name: "Build Bot")]
        let session = makeSession(channels: rooms, port: port)
        session.status.connection = .online
        _ = session.presence.apply(.init(
            from: rooms[0].roomJID.with(resource: "Ana")!, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        ))

        await session.loadHomeRoomBots()
        await session.loadHomeRoomBots()

        #expect(port.roomBotRequests == [rooms[0].roomJID])
        #expect(dashboard(session).people.bots.map(\.displayName) == ["Build Bot"])
    }

    private func dashboard(_ session: SessionCoordinator) -> HomeDashboard {
        HomeDashboard(session: session, now: now, timeZone: zone, locale: Locale(identifier: "en_GB"))
    }

    private func makeSession(channels: [Channel] = [], port: FakePort = FakePort()) -> SessionCoordinator {
        let session = SessionCoordinator(account: .init(jid: jid("ana"), nick: "Ana Lindqvist"), port: port)
        session.directory.apply(.init(spaces: [], channels: channels))
        return session
    }

    private func jid(_ name: String) -> BareJID {
        BareJID(parsing: "\(name)@waddle.test")!
    }
}
