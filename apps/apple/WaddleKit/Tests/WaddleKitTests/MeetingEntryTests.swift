import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// From an open meeting into its room and call, through the ordinary room
/// join and call admission.
@MainActor
struct MeetingEntryTests {
    private let port = FakePort()
    private let session: SessionCoordinator
    private let now = Date(timeIntervalSince1970: 1_800_000_000)
    private let occupant = JID(parsing: "room@muc.waddle.test/alice")!

    init() {
        session = SessionCoordinator(
            account: AccountIdentity(jid: callOwn.bare, nick: "alice", resource: callOwn.resource), port: port,
            handlesCalls: true)
        session.status.connection = .online
        list(Channel(roomJID: groupRoom, name: "Planning", autojoin: true))
    }

    @Test func joiningShowsTheRoomThenJoinsItsCallWithTheCameraOff() async {
        let visit = visit()
        var shown: [ConversationID] = []
        let entering = Task {
            await visit.enter(.joiningCall) {
                // Never a call in a room the person cannot see.
                #expect(session.calls.state == .idle)
                shown.append($0)
            }
        }
        await eventually { port.joined == [groupRoom] }
        #expect(visit.entering == .joiningCall)
        #expect(shown.isEmpty)
        #expect(session.calls.state == .idle)

        letIn()

        await eventually { !port.callSends.isEmpty }
        #expect(shown == [.room(groupRoom)])
        guard case let .joiningGroup(attempt) = session.calls.state else {
            Issue.record("Expected to be joining the meeting's call")
            return
        }
        #expect(attempt.room == groupRoom)
        #expect(attempt.media == CallMedia(audio: true, video: false))
        session.calls.clear()
        await entering.value
        #expect(visit.entering == nil)
        #expect(visit.problem == nil)
    }

    @Test func openingTheRoomJoinsNoCall() async {
        letIn()
        let (visit, shown) = await enter(.openingRoom)
        #expect(shown == [.room(groupRoom)])
        #expect(visit.problem == nil)
        #expect(session.calls.state == .idle)
        #expect(port.callSends.isEmpty)
    }

    @Test(arguments: [
        ("registration-required", .notInvited), ("not-authorized", .needsPassword), ("item-not-found", .notFoundOrNotInvited),
        ("forbidden", .refused), ("not-allowed", .refused), (nil, .failed),
    ] as [(String?, MeetingProblem)])
    func aRefusedJoinSaysWhyAndShowsNothing(_ condition: String?, _ problem: MeetingProblem) async {
        let visit = visit()
        var shown: [ConversationID] = []
        let entering = Task { await visit.enter(.joiningCall) { shown.append($0) } }
        await eventually { port.joined == [groupRoom] }
        session.handle(.presence(WirePresence(from: occupant, kind: .error(condition: condition))))
        await entering.value
        #expect(visit.problem == problem)
        #expect(visit.entering == nil)
        #expect(shown.isEmpty)
        #expect(session.calls.state == .idle)
        // A refused room is not asked again on every reconnect.
        #expect(session.onDemandRooms.isEmpty)
    }

    @Test func aConnectionLostWhileJoiningIsAFailure() async {
        let visit = visit()
        let entering = Task { await visit.enter(.joiningCall) { _ in Issue.record("Nothing to show") } }
        await eventually { port.joined == [groupRoom] }
        session.handle(.disconnected)
        await entering.value
        #expect(visit.problem == .failed)
        #expect(visit.entering == nil)
        // Nobody is taken into the room by the reconnect either.
        #expect(session.onDemandRooms.isEmpty)
    }

    @Test func aConnectionLostOnceInTheRoomJoinsNoCall() async {
        port.groupCallMixerRequests.isHolding = true
        letIn()
        let visit = visit()
        let entering = Task { await visit.enter(.joiningCall) { _ in Issue.record("Nothing to show") } }
        await eventually { port.groupCallMixerRequests.count == 1 }
        session.handle(.disconnected)
        port.groupCallMixerRequests.release()
        await entering.value
        #expect(visit.problem == .failed)
        #expect(session.calls.state == .idle)
    }

    @Test func offlineNothingIsSent() async {
        session.status.connection = .offline(retryAt: nil)
        let (visit, shown) = await enter(.joiningCall)
        #expect(visit.problem == .failed)
        #expect(shown.isEmpty)
        #expect(port.joined.isEmpty)
    }

    @Test func aRoomTheAccountWasJustAddedToIsLookedUpFirst() async {
        session.directory.apply(.empty)
        port.topology = Topology(spaces: [], channels: [Channel(roomJID: groupRoom, name: "Planning")])
        letIn()
        let (visit, shown) = await enter(.openingRoom)
        #expect(visit.problem == nil)
        #expect(shown == [.room(groupRoom)])
        #expect(session.directory.channel(for: groupRoom)?.name == "Planning")
        #expect(port.roomVisibilityRequests.isEmpty)
    }

    /// What the server answers someone who is not invited to an event's own
    /// room, and what it answers when there is no such room. Joining to
    /// find out which would make a missing room.
    @Test(arguments: [.joiningCall, .openingRoom] as [MeetingVisit.Entry])
    func aRoomTheServerDoesNotShowIsNotJoined(_ entry: MeetingVisit.Entry) async {
        list()
        port.visibleRooms = .success([])
        let (visit, shown) = await enter(entry)
        #expect(visit.problem == .notFoundOrNotInvited)
        #expect(shown.isEmpty)
        #expect(port.roomVisibilityRequests == [groupRoom])
        #expect(port.joined.isEmpty)
    }

    /// `internal-server-error`: the server could not look it up. Nothing
    /// is known about the room or the invitation.
    @Test(arguments: [.rejected, .timeout, .failed] as [PortError])
    func aRoomTheServerCannotLookUpIsAFailureToTryAgain(_ error: PortError) async {
        list()
        port.visibleRooms = .failure(error)
        let (visit, _) = await enter(.joiningCall)
        #expect(visit.problem == .failed)
        #expect(port.joined.isEmpty)

        port.visibleRooms = .success([groupRoom])
        letIn()
        let (again, shown) = await enter(.openingRoom)
        #expect(again.problem == nil)
        #expect(shown == [.room(groupRoom)])
    }

    @Test func anUnlistedRoomTheServerShowsIsJoined() async {
        list()
        port.visibleRooms = .success([groupRoom])
        let visit = visit()
        var shown: [ConversationID] = []
        let entering = Task { await visit.enter(.openingRoom) { shown.append($0) } }
        await eventually { port.joined == [groupRoom] }
        #expect(port.joined == [groupRoom])
        letIn()
        await entering.value
        #expect(shown == [.room(groupRoom)])
    }

    /// The server names its room service; it is not guessed.
    @Test func roomsOfTheServersOwnServiceAreKnownByTheServicesName() async {
        list()
        port.roomServiceResult = .success(BareJID(localpart: nil, domain: "rooms.waddle.test")!)
        let (visit, _) = await enter(.openingRoom)
        #expect(visit.problem == .onAnotherServer)
        #expect(port.roomVisibilityRequests.isEmpty)
        #expect(port.joined.isEmpty)
    }

    /// Whose room it is cannot be told, so it is not called another server's.
    @Test func aRoomServiceThatWasNotFoundIsAFailureToTryAgain() async {
        list()
        port.roomServiceResult = .failure(.failed)
        let (visit, _) = await enter(.joiningCall)
        #expect(visit.problem == .failed)
        #expect(port.roomVisibilityRequests.isEmpty)
        #expect(port.joined.isEmpty)
    }

    @Test func nothingIsSentToARoomOnAnotherServerOrToAGroupChat() async {
        let elsewhere = BareJID(parsing: "room@muc.example.org")!
        let (visit, shown) = await enter(.joiningCall, room: elsewhere)
        #expect(visit.problem == .onAnotherServer)
        #expect(shown.isEmpty)

        list(Channel(roomJID: groupRoom, name: "Friends", isGroupDM: true))
        let (groupChat, _) = await enter(.joiningCall)
        #expect(groupChat.problem == .groupChat)

        // One the account is not in: the server names them so.
        list()
        let unlisted = BareJID(parsing: "group-dm-1@muc.waddle.test")!
        let (notInIt, _) = await enter(.joiningCall, room: unlisted)
        #expect(notInIt.problem == .notFoundOrNotInvited)
        #expect(!port.joined.contains(unlisted))
        #expect(!port.joined.contains(elsewhere))

        // The room service itself is an address too, but no room.
        let service = BareJID(parsing: "muc.waddle.test")!
        let (noRoom, _) = await enter(.joiningCall, room: service)
        #expect(noRoom.problem == .notFoundOrNotInvited)
        #expect(!port.joined.contains(service))
        #expect(port.roomVisibilityRequests.isEmpty)
    }

    @Test func aRoomTheAccountLeftIsNotRejoinedBehindItsBack() async {
        list(Channel(roomJID: groupRoom, name: "Planning", hasLeft: true))
        let (visit, shown) = await enter(.joiningCall)
        #expect(visit.problem == .leftRoom)
        #expect(shown.isEmpty)
        #expect(port.joined.isEmpty)
    }

    @Test func anotherCallIsNeverReplaced() async {
        letIn()
        #expect(await session.calls.startCall(to: callPeer.bare, media: callAudio))
        let call = session.calls.state
        let (visit, shown) = await enter(.joiningCall)
        #expect(visit.problem == .inAnotherCall)
        #expect(shown.isEmpty)
        #expect(session.calls.state == call)

        // Reading along in the room is fine.
        let (reading, room) = await enter(.openingRoom)
        #expect(reading.problem == nil)
        #expect(room == [.room(groupRoom)])
        #expect(session.calls.state == call)
        session.calls.clear()
    }

    @Test func aCallThatBeginsWhileTheRoomAnswersIsNotReplacedEither() async {
        let visit = visit()
        let entering = Task { await visit.enter(.joiningCall) { _ in Issue.record("Nothing to show") } }
        await eventually { port.joined == [groupRoom] }
        #expect(await session.calls.startCall(to: callPeer.bare, media: callAudio))
        let call = session.calls.state
        letIn()
        await entering.value
        #expect(visit.problem == .inAnotherCall)
        #expect(session.calls.state == call)
        session.calls.clear()
    }

    /// The device has one line, whichever account is shown.
    @Test func aCallOnAnotherAccountIsNotReplacedEither() async {
        let line = CallLine()
        line.connect(session.calls, for: AccountKey(origin: URL(string: "https://one.test")!, jid: callOwn.bare))
        let other = SessionCoordinator(
            account: AccountIdentity(jid: callPeer.bare, nick: "bob", resource: "other"), port: FakePort(),
            handlesCalls: true)
        other.status.connection = .online
        line.connect(other.calls, for: AccountKey(origin: URL(string: "https://two.test")!, jid: callPeer.bare))

        let visit = visit()
        let entering = Task { await visit.enter(.joiningCall) { _ in Issue.record("Nothing to show") } }
        await eventually { port.joined == [groupRoom] }
        #expect(await other.calls.startCall(to: callOwn.bare, media: callAudio))
        letIn()
        await entering.value
        #expect(visit.problem == .inAnotherCall)

        let (again, shown) = await enter(.joiningCall)
        #expect(again.problem == .inAnotherCall)
        #expect(shown.isEmpty)
        #expect(session.calls.state == .idle)
        other.calls.clear()
    }

    @Test func joiningTheCallOneIsInOnlyShowsTheRoom() async {
        letIn()
        let call = CallState.inGroup(GroupCall(room: groupRoom, sid: "g1", media: callAudio, join: groupJoin, nick: "alice"))
        session.calls.transition(call)
        let sends = port.callSends
        let (visit, shown) = await enter(.joiningCall)
        #expect(visit.problem == nil)
        #expect(shown == [.room(groupRoom)])
        #expect(session.calls.state == call)
        #expect(port.callSends == sends)
        session.calls.clear()
    }

    @Test func aRoomWithoutCallsSaysSo() async {
        port.groupCallMixers[groupRoom] = .some(nil)
        letIn()
        let (visit, shown) = await enter(.joiningCall)
        #expect(visit.problem == .noCalls)
        #expect(shown.isEmpty)
        #expect(session.calls.state == .idle)
    }

    /// Not knowing is not a no: the call itself asks again and says so.
    @Test func aCallServiceThatDoesNotAnswerIsNotARoomWithoutCalls() async {
        port.groupCallMixerLookupFails = true
        letIn()
        let (visit, shown) = await enter(.joiningCall)
        #expect(visit.problem == nil)
        #expect(visit.offersCall)
        #expect(shown == [.room(groupRoom)])
        #expect(session.calls.roomsWithoutCallService.isEmpty)
    }

    @Test func aRoomWithoutCallsIsKnownBeforeGoingIn() async {
        port.groupCallMixers[groupRoom] = .some(nil)
        let visit = visit()
        #expect(visit.offersCall)
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { !visit.offersCall }
        #expect(!visit.offersCall)
        #expect(port.joined.isEmpty)
    }

    /// An event can name any room; only the account's own are asked about.
    @Test(arguments: ["room@muc.example.org", "muc.waddle.test"])
    func noOtherAddressIsAskedForItsCalls(_ address: String) async {
        let visit = visit(room: BareJID(parsing: address)!)
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        try? await Task.sleep(for: .milliseconds(50))
        #expect(port.groupCallMixerLookups.isEmpty)
    }

    /// The refusal still counts: the room is not asked on every reconnect.
    @Test func aRefusalAfterLeavingTheMeetingIsStillHeeded() async {
        let visit = visit()
        let entering = Task { await visit.enter(.joiningCall) { _ in Issue.record("Nothing to show") } }
        await eventually { port.joined == [groupRoom] }
        visit.leave()
        session.handle(.presence(WirePresence(from: occupant, kind: .error(condition: "registration-required"))))
        await entering.value
        #expect(session.onDemandRooms.isEmpty)
        #expect(visit.problem == nil)
    }

    /// Someone who went elsewhere is not pulled into a room and a live call.
    @Test func leavingTheMeetingDropsAJoinOnItsWay() async {
        let visit = visit()
        let entering = Task { await visit.enter(.joiningCall) { _ in Issue.record("Nothing to show") } }
        await eventually { port.joined == [groupRoom] }
        visit.leave()
        #expect(visit.entering == nil)
        letIn()
        await entering.value
        #expect(visit.problem == nil)
        #expect(session.calls.state == .idle)
    }

    @Test func aSecondPressWhileJoiningDoesNothing() async {
        let visit = visit()
        var shown: [ConversationID] = []
        let first = Task { await visit.enter(.openingRoom) { shown.append($0) } }
        await eventually { port.joined == [groupRoom] }
        await visit.enter(.joiningCall) { shown.append($0) }
        #expect(visit.entering == .openingRoom)
        letIn()
        await first.value
        #expect(shown == [.room(groupRoom)])
        #expect(session.calls.state == .idle)
    }

    @Test(arguments: [-901, 1_800] as [TimeInterval])
    func theCallCannotBeJoinedOutsideTheMeeting(_ offset: TimeInterval) async {
        letIn()
        let (visit, shown) = await enter(.joiningCall, at: now + offset)
        #expect(shown.isEmpty)
        #expect(visit.problem == nil)
        #expect(session.calls.state == .idle)

        let (_, room) = await enter(.openingRoom, at: now + offset)
        #expect(room == [.room(groupRoom)])
    }

    private func visit(room: BareJID = groupRoom, at time: Date? = nil) -> MeetingVisit {
        session.events.remove("m")
        session.events.save(CommunityEvent(
            id: "m", uid: "m", title: "Planning", workspaceRoom: room, start: .instant(now), end: .instant(now + 1_800)))
        let time = time ?? now
        return MeetingVisit(MeetingLink(eventID: "m"), in: session, timeZone: .gmt) { time }
    }

    private func enter(
        _ entry: MeetingVisit.Entry, room: BareJID = groupRoom, at time: Date? = nil
    ) async -> (MeetingVisit, shown: [ConversationID]) {
        let visit = visit(room: room, at: time)
        var shown: [ConversationID] = []
        await visit.enter(entry) { shown.append($0) }
        return (visit, shown)
    }

    private func list(_ channels: Channel...) {
        port.topology = Topology(spaces: [], channels: channels)
        session.directory.apply(port.topology)
    }

    /// The room answers the join with our own presence.
    private func letIn() {
        session.handle(.presence(WirePresence(
            from: occupant, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: callOwn, statusCodes: [110]))))
    }
}
