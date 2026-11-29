import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct HomeCallRosterTests {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)
    private let room = Channel(roomJID: groupRoom, name: "Design", spaceID: nil)

    @Test func connectedHuddleUsesTheSameRosterAsTheStage() {
        let session = makeSession()
        let joined = JID(parsing: "kim@waddle.test/desktop")!
        let departed = JID(parsing: "lee@waddle.test/desktop")!
        session.handle(.presence(.init(from: joined, kind: .available)))
        advertise("Lee", as: departed, in: session)
        session.calls.transition(.inGroup(.init(room: groupRoom, sid: "group", media: callAudio, join: groupJoin, nick: "Alice")))
        let media = CallMediaRoster(phase: .connected, participantIdentities: [callOwn.description, joined.description])
        let stage = GroupCallStage(state: session.calls.state, media: media.phase)!
        let stageRoster = session.callRoster(of: stage, media: media)

        let home = dashboard(session, media: media)

        #expect(stageRoster.map(\.jid) == [callOwn.bare, joined.bare])
        #expect(home.activity.first?.people == stageRoster)
        #expect(home.people.huddle.map(\.jid) == [joined.bare])
        #expect(home.people.around.isEmpty)
        #expect(!copy(of: home).kicker.contains("around"))
        #expect(copy(of: home).summary == "1 active call · 1 friend online")
    }

    @Test func aLiveRoomStaysVisibleWhileJoining() async {
        let port = FakePort()
        let session = makeSession(port: port)
        session.status.connection = .online
        session.handle(.presence(.init(
            from: groupRoom.with(resource: "Alice")!, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: callOwn, statusCodes: [110])
        )))
        advertise("Kim", in: session)
        #expect(dashboard(session).liveCount == 1)
        await session.discoverGroupCallService(in: groupRoom)
        let joining = Task { await session.joinLiveRoomCall(in: groupRoom) }
        await eventually { !port.callSends.isEmpty }

        let home = dashboard(session)

        #expect(home.liveCount == 1)
        #expect(home.activity.map(\.conversation) == [room.conversation])
        #expect(home.activity.first?.kicker == "Connecting")
        #expect(home.activity.first?.action == .open(room.conversation))
        #expect(home.activity.first?.people.map(\.nick) == ["Kim"])
        session.calls.clear()
        _ = await joining.value
    }

    @Test func aPrivateCallStatusLeavesAnAvailableFriendInAround() {
        let session = makeSession()
        let peer = JID(parsing: "kim@waddle.test/desktop")!
        session.handle(.presence(.init(from: peer, kind: .available)))
        session.handle(.activityChanged(jid: peer.bare, activity: .init(general: "talking", specific: "on_the_phone")))

        let home = dashboard(session)

        #expect(home.people.around.map(\.jid) == [peer.bare])
        #expect(home.people.around.first?.isInCall == true)
        #expect(home.people.huddle.isEmpty)
        #expect(copy(of: home).summary == "1 friend online")
    }

    @Test func occupantsWithOnlyNicksCountInTheCallAndHeroButHaveNoDMRows() {
        let session = makeSession()
        advertise("Kim", in: session)
        advertise("Lee", in: session)

        let home = dashboard(session)

        #expect(home.activity.first?.people.map(\.nick) == ["Kim", "Lee"])
        #expect(copy(of: home).kicker.hasSuffix(" · 2 in a huddle"))
        #expect(home.people.huddle.isEmpty)
    }

    private func advertise(_ name: String, as owner: JID? = nil, in session: SessionCoordinator) {
        session.calls.groupPresence.apply(groupWire(nick: name, media: callAudio, realJID: owner))
    }

    private func makeSession(port: FakePort = FakePort()) -> SessionCoordinator {
        let session = SessionCoordinator(account: .init(jid: callOwn.bare, nick: "Alice"), port: port)
        session.directory.apply(.init(spaces: [], channels: [room]))
        return session
    }

    private func dashboard(_ session: SessionCoordinator, media: CallMediaRoster? = nil) -> HomeDashboard {
        .init(session: session, now: now, callMediaRoster: media)
    }

    private func copy(of dashboard: HomeDashboard) -> HomeDashboard.Copy {
        dashboard.copy(at: now, timeZone: TimeZone(secondsFromGMT: 0)!, locale: Locale(identifier: "en_GB"))
    }
}
