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
    }

    @Test func noRoomsGuidanceWaitsForTopologyAndOnlyAppearsWhenQuiet() {
        let session = SessionCoordinator(account: .init(jid: jid("ana"), nick: "Ana"), port: FakePort())
        #expect(dashboard(session).roomGuidance == .loading)
        session.directory.apply(.init(spaces: [], channels: []))
        session.directory.touchDirect(jid("jo"), at: now, preview: "Hi")
        #expect(dashboard(session).roomGuidance == .noRooms)
        #expect(dashboard(session).nextAction == .browseRooms)
        session.unread.set(1, for: .direct(jid("jo")))
        #expect(dashboard(session).roomGuidance == nil)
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
        #expect(copy(for: home).summary == "1 mention · 6 unread messages · 5 thread replies")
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

    @Test func railMarksPrivateCallPresenceInAroundAndDeduplicatesBots() async {
        let rooms = ["Design", "General"].map(room)
        let port = FakePort()
        let session = makeSession(channels: rooms, port: port)
        session.status.connection = .online
        for (name, show) in [("ada", nil), ("jo", "away"), ("build-bot", nil)] {
            _ = session.presence.apply(.init(
                from: jid(name).with(resource: "test")!, kind: .available, show: show, status: nil, hats: [],
                occupant: nil, idleSince: nil
            ))
        }
        session.directory.touchDirect(jid("lee"), at: now, preview: nil)
        for room in rooms {
            port.roomBots[room.roomJID] = [.init(jid: jid("build-bot"), name: "Build Bot")]
            await session.refreshRoomBots(in: room.roomJID)
        }
        let changes = Changes()
        let before = withObservationTracking { dashboard(session) } onChange: {
            MainActor.assumeIsolated { changes.observed = true }
        }
        #expect(before.people.around.map(\.jid) == [jid("ada")])
        session.handle(.activityChanged(jid: jid("ada"), activity: .init(general: "talking", specific: "on_the_phone")))
        #expect(changes.observed)
        let rail = dashboard(session).people
        #expect(rail.huddle.isEmpty)
        #expect(rail.around.map(\.jid) == [jid("ada")])
        #expect(rail.around.first?.isInCall == true)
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
        #expect(home.roomGuidance == nil)
        session.calls.clear()
    }

    @Test func capturedDeclineDoesNotEndACallAnsweredFromAnotherSurface() async throws {
        let port = FakePort()
        let session = makeSession(port: port)
        let caller = jid("jo").with(resource: "phone")!
        session.calls.handle(.init(from: caller, sid: "incoming", kind: .propose(.init(audio: true, video: false))))
        defer { session.calls.clear() }
        let decline = try #require(dashboard(session).activity.first?.endAction)
        #expect(await session.calls.answer(sid: "incoming"))

        await decline.perform(using: session.calls)

        #expect(session.calls.state.sid == "incoming")
        #expect(!port.callSends.contains(.finish(caller, "incoming", .cancel)))
    }

    @Test func recentDMsDistinguishMatchingNamesByAddress() {
        let session = makeSession()
        let otherJo = BareJID(parsing: "jo@remote.test")!
        for peer in [jid("jo"), otherJo, jid("lee")] {
            session.directory.touchDirect(peer, at: now, preview: "Hi")
        }

        let messages = dashboard(session).directMessages
        #expect(messages.first { $0.id == jid("jo") }?.accessibilityName == "jo (jo@waddle.test)")
        #expect(messages.first { $0.id == otherJo }?.accessibilityName == "jo (jo@remote.test)")
        #expect(messages.first { $0.id == jid("jo") }?.disambiguatingAddress == "jo@waddle.test")
        #expect(messages.first { $0.id == otherJo }?.disambiguatingAddress == "jo@remote.test")
        #expect(messages.first { $0.id == jid("lee") }?.disambiguatingAddress == nil)
        #expect(messages.first { $0.id == jid("lee") }?.accessibilityName == "lee (lee@waddle.test)")
    }

    @Test func unreadSummaryExcludesCallPeersBeforeLimitingDMRows() {
        let session = makeSession()
        let peer = jid("jo")
        session.directory.touchDirect(peer, at: now, preview: "A call")
        session.unread.set(5, for: .direct(peer))
        session.calls.elsewhere.apply(.init(
            from: jid("ana").with(resource: "phone")!, to: peer.with(resource: "tablet"), sid: "elsewhere", kind: .proceed
        ), own: jid("ana"), device: jid("ana").with(resource: "desktop"), at: now)
        for index in 1...7 {
            session.directory.touchDirect(jid("peer-\(index)"), at: now.addingTimeInterval(-Double(index)), preview: nil)
        }
        session.unread.set(2, for: .direct(jid("peer-7")))

        let home = dashboard(session)
        #expect(home.directMessages.map(\.id) == (1...6).map { jid("peer-\($0)") })
        #expect(copy(for: home).summary == "2 unread messages · 1 active call")
    }

    @Test func attentionUsesTheLiveCallActionAndReportsWhenThatJoinBecomesUnavailable() async throws {
        let channel = room("Design")
        let session = makeSession(channels: [channel])
        let participant = channel.roomJID.with(resource: "Jo")!
        session.status.connection = .online
        _ = session.presence.apply(.init(
            from: channel.roomJID.with(resource: "Ana")!, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        ))
        session.calls.groupPresence.apply(.init(
            from: participant, kind: .available, groupCall: .init(isPreparing: false, media: .init(audio: true, video: false))
        ))
        session.unread.liveMessage(in: channel.conversation, isMine: false, mentionsMe: true)
        await session.discoverGroupCallService(in: channel.roomJID)
        let attention = try #require(dashboard(session).attention.first)
        #expect(attention.action == .join(channel.roomJID))
        #expect(attention.actionTitle == "Join")

        session.calls.groupPresence.apply(.init(from: participant, kind: .unavailable))
        let outcome = await session.joinLiveRoomCall(in: channel.roomJID)
        #expect(outcome == .unavailable)
        #expect(outcome.unavailableMessage == CallEndReason.error.summary)
        #expect(LiveRoomCallJoinResult.failed.unavailableMessage == nil)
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
        HomeDashboard(session: session, now: now)
    }

    private func copy(for home: HomeDashboard) -> HomeDashboard.Copy {
        home.copy(at: now, timeZone: zone, locale: Locale(identifier: "en_GB"))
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
