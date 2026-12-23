import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// Media runs over LiveKit, so a call outlives the XMPP stream it was set up
/// on for as long as its media does. One rule with the web and Android.
@MainActor @Suite("Calls during an XMPP outage") struct CallOutageTests {
    private let port = FakePort()
    private let media = RecordingCallMedia()
    private let clock = OutageClock()
    private let coordinator: SessionCoordinator

    init() {
        coordinator = SessionCoordinator(
            account: AccountIdentity(jid: callOwn.bare, nick: "alice", resource: callOwn.resource),
            port: port, handlesCalls: true, callMedia: media)
        coordinator.calls.outageTiming.sleep = { [clock] in try await clock.sleep($0) }
        coordinator.start()
    }

    /// Puts the account in a 1:1 call with bob, media connected.
    private func talkToBob() async {
        port.emit(.call(CallEvent(from: callPeer, sid: "c1", kind: .propose(callAudio))))
        await eventually { coordinator.calls.state != .idle }
        #expect(await coordinator.calls.acceptIncoming())
        port.emit(.call(CallEvent(from: callPeer, sid: "c1", kind: .sessionInitiate(join: callJoin, media: callAudio))))
        await eventually { media.calls == [.connect(callJoin, callAudio)] && port.callSends.count == 3 }
        port.callSends = []
    }

    @Test func aRejectedSignInEndsTheCallAtOnce() async {
        await talkToBob()

        port.emit(.authenticationFailed)
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        await eventually { media.calls.last == .disconnect }
        #expect(media.calls.last == .disconnect)
        await coordinator.stop()
    }

    @Test func aCallWithMediaOutlivesTheStream() async {
        await talkToBob()

        await loseTheStream()
        await clock.pass(.seconds(60))
        // It was looked at, and goes on to the next look.
        await eventually { clock.sleeps.count == 2 }

        #expect(clock.sleeps == [.seconds(60), .seconds(60)])
        #expect(coordinator.calls.state.isEstablished)
        #expect(media.calls == [.connect(callJoin, callAudio)])
        #expect(port.callSends.isEmpty)
        await coordinator.stop()
    }

    /// The other side's hang-up cannot reach us, so the microphone must not
    /// stay open for as long as the app keeps trying to reconnect.
    @Test func aCallEndsWhenTheStreamHasBeenGoneForSixMinutes() async {
        await talkToBob()

        await loseTheStream()
        await clock.pass(.seconds(60), times: 5)
        await eventually { clock.sleeps.count == 6 }
        #expect(coordinator.calls.state.isEstablished)
        await clock.pass(.seconds(60))
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        await eventually { media.calls.last == .disconnect }
        #expect(media.calls.last == .disconnect)
        await coordinator.stop()
    }

    @Test func aStreamThatComesBackCallsTheLimitOff() async {
        await talkToBob()

        await loseTheStream()
        await eventually { !clock.isIdle }
        await bringTheStreamBack()
        await eventually { clock.isIdle }

        #expect(clock.isIdle)
        #expect(coordinator.calls.state.isEstablished)
        await coordinator.stop()
    }

    /// Every failed attempt to reconnect reports the stream lost again.
    @Test func failedReconnectsDoNotStartTheLimitOver() async {
        await talkToBob()

        await loseTheStream()
        for _ in 0..<6 {
            await loseTheStream()
            await clock.pass(.seconds(60))
        }
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        #expect(clock.sleeps.count == 6)
        await coordinator.stop()
    }

    @Test func aCallWhoseMediaNeverConnectsEndsAfterTheGrace() async {
        media.holdConnect = true
        await talkToBob()

        await loseTheStream()
        await clock.pass(.seconds(60))
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        media.releaseConnect()
        await coordinator.stop()
    }

    @Test func aCallWhoseMediaIsStillReconnectingAfterTheGraceEnds() async {
        await talkToBob()
        await eventually { media.onPhaseChange != nil }

        await loseTheStream()
        media.onPhaseChange?(.reconnecting)
        await clock.pass(.seconds(60))
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        await coordinator.stop()
    }

    @Test func mediaThatStartsReconnectingAfterTheFirstMinuteHasUntilTheNext() async {
        await talkToBob()
        await eventually { media.onPhaseChange != nil }

        await loseTheStream()
        await clock.pass(.seconds(60))
        await eventually { clock.sleeps.count == 2 }
        media.onPhaseChange?(.reconnecting)
        #expect(coordinator.calls.state.isEstablished)
        await clock.pass(.seconds(60))
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        await coordinator.stop()
    }

    @Test func mediaThatDropsDuringTheOutageEndsTheCall() async {
        await talkToBob()

        await loseTheStream()
        media.onFailure?()
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.connectivityError)))
        await coordinator.stop()
    }

    /// Nothing is left to carry the rest of its setup.
    @Test func aCallStillBeingPlacedEndsWithTheStream() async {
        #expect(await coordinator.calls.startCall(to: callPeer.bare, media: callAudio))
        let sid = coordinator.calls.state.sid ?? ""

        await loseTheStream()

        #expect(coordinator.calls.state == .ended(sid: sid, reason: .error))
        await coordinator.stop()
    }

    @Test func aRingNobodyAnsweredIsAnsweredOnTheNextStream() async {
        await bobRings()

        await loseTheStream()
        #expect(coordinator.calls.state == .incoming(IncomingCall(from: callPeer, sid: "c1", media: callAudio)))
        await bringTheStreamBack()
        port.callSends = []
        #expect(await coordinator.calls.acceptIncoming())
        port.emit(.call(CallEvent(from: callPeer, sid: "c1", kind: .sessionInitiate(join: callJoin, media: callAudio))))
        await eventually { media.calls == [.connect(callJoin, callAudio)] }

        #expect(coordinator.calls.state.isEstablished)
        #expect(media.calls == [.connect(callJoin, callAudio)])
        #expect(port.callSends.first == .proceed(callPeer, "c1"))
        await coordinator.stop()
    }

    /// The answer fails and the ring is back to be answered again. The core
    /// would take it while the next stream is being opened, but that stream
    /// may never come up, so the answer is not handed over before then.
    @Test func anAnswerPressedDuringTheOutageLeavesTheRing() async {
        await bobRings()
        await loseTheStream()
        port.callSends = []

        #expect(await !coordinator.calls.acceptIncoming())
        #expect(coordinator.calls.lastError == "call proceed failed")
        // A failed reconnect after it does not end the ring either.
        port.emit(.disconnected)
        await bringTheStreamBack()

        #expect(coordinator.calls.state == .incoming(IncomingCall(from: callPeer, sid: "c1", media: callAudio)))
        #expect(port.callSends.isEmpty)
        #expect(await coordinator.calls.acceptIncoming())
        #expect(port.callSends == [.proceed(callPeer, "c1")])
        await coordinator.stop()
    }

    @Test func anAnsweredCallStillBeingSetUpEndsWithTheStream() async {
        await bobRings()
        #expect(await coordinator.calls.acceptIncoming())

        await loseTheStream()

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .error))
        await coordinator.stop()
    }

    /// Signed out before its hang-up went out: the next session owes nothing.
    @Test func anAnsweredCallGivenUpIsNotEndedByTheNextSession() async {
        await bobRings()
        #expect(await coordinator.calls.acceptIncoming())
        port.callSends = []

        coordinator.calls.streamLost()
        coordinator.calls.clear()
        for _ in 0..<20 { await Task.yield() }

        #expect(port.callSends.isEmpty)
        await coordinator.stop()
    }

    /// No stream will ever carry an answer.
    @Test func aRejectedSignInEndsARingNobodyAnswered() async {
        await bobRings()
        port.callSends = []

        port.emit(.authenticationFailed)
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .error))
        #expect(port.callSends.isEmpty)
        await coordinator.stop()
    }

    @Test func anotherAccountsOutageLeavesThisCallAlone() async {
        await talkToBob()
        let otherPort = FakePort()
        let other = SessionCoordinator(
            account: AccountIdentity(jid: BareJID(parsing: "me@b.example")!, nick: "me", resource: "r"),
            port: otherPort, handlesCalls: true, callMedia: RecordingCallMedia())
        let line = CallLine()
        line.connect(coordinator.calls, for: accountKey("a.example", callOwn.bare))
        line.connect(other.calls, for: accountKey("b.example", BareJID(parsing: "me@b.example")!))
        other.start()

        otherPort.emit(.disconnected)
        otherPort.emit(.authenticationFailed)
        await eventually { other.connection == .authenticationFailed }

        #expect(clock.sleeps.isEmpty)
        #expect(coordinator.calls.state.isEstablished)
        #expect(media.calls == [.connect(callJoin, callAudio)])
        #expect(port.callSends.isEmpty)
        await other.stop()
        await coordinator.stop()
    }

    @Test func aHangUpDuringTheOutageReachesTheOtherSideOnTheNextStream() async {
        await talkToBob()
        await loseTheStream()
        port.callResults["terminate"] = false
        await coordinator.calls.hangUp()
        #expect(coordinator.calls.state == .idle)
        port.callSends = []
        port.callResults["terminate"] = true

        await bringTheStreamBack()
        await eventually { port.callSends.count == 2 }
        #expect(port.callSends == [.terminate(callPeer, "c1", .success), .finish(callPeer, "c1", nil)])

        // Said once: the stream after that has nothing to add.
        port.callSends = []
        await loseTheStream()
        await bringTheStreamBack()
        for _ in 0..<20 { await Task.yield() }
        #expect(port.callSends.isEmpty)
        await coordinator.stop()
    }

    @Test func aHangUpThatFailsAgainIsStillOwed() async {
        await talkToBob()
        await loseTheStream()
        port.callResults["terminate"] = false
        await coordinator.calls.hangUp()
        port.callSends = []
        await bringTheStreamBack()
        await eventually { port.callSends == [.terminate(callPeer, "c1", .success)] }
        await loseTheStream()
        port.callSends = []
        port.callResults["terminate"] = true

        await bringTheStreamBack()
        await eventually { port.callSends.count == 2 }

        #expect(port.callSends == [.terminate(callPeer, "c1", .success), .finish(callPeer, "c1", nil)])
        await coordinator.stop()
    }

    /// The core takes a stanza for a stream that is still being opened, and
    /// loses it with that attempt.
    @Test func aDeclineOutlivesAnAttemptToReconnectThatFails() async {
        await bobRings()
        await loseTheStream()
        port.callSends = []
        port.openStream()

        _ = await coordinator.calls.declineIncoming()
        #expect(coordinator.calls.state == .idle)
        await loseTheStream()
        #expect(port.callSends.isEmpty)

        await expectOnTheNextStream([.reject(callPeer, "c1", false)])
        await coordinator.stop()
    }

    @Test func aDeclineIsSaidOnceWhenTheStreamBeingOpenedComesUp() async {
        await bobRings()
        await loseTheStream()
        port.callSends = []
        port.openStream()

        _ = await coordinator.calls.declineIncoming()

        await expectOnTheNextStream([.reject(callPeer, "c1", false)])
        await coordinator.stop()
    }

    @Test func aCallTakenBackOutlivesAnAttemptToReconnectThatFails() async {
        #expect(await coordinator.calls.startCall(to: callPeer.bare, media: callAudio))
        let sid = coordinator.calls.state.sid ?? ""
        port.callSends = []

        await loseTheStreamWithTheNextOneOpening()
        await loseTheStream()

        await expectOnTheNextStream([.retract(callPeer.bare, sid)])
        await coordinator.stop()
    }

    @Test func anAnsweredCallGivenUpOutlivesAnAttemptToReconnectThatFails() async {
        await bobRings()
        #expect(await coordinator.calls.acceptIncoming())
        port.callSends = []

        await loseTheStreamWithTheNextOneOpening()
        await loseTheStream()

        await expectOnTheNextStream([.finish(callPeer, "c1", .cancel)])
        await coordinator.stop()
    }

    @Test func aCallBobAnsweredGivenUpOutlivesAnAttemptToReconnectThatFails() async {
        #expect(await coordinator.calls.startCall(to: callPeer.bare, media: callAudio))
        let sid = coordinator.calls.state.sid ?? ""
        port.emit(.call(CallEvent(from: callPeer, sid: sid, kind: .proceed)))
        await eventually { port.callSends.last == .initiate(callPeer, callOwn, sid, callAudio) }
        port.callSends = []

        await loseTheStreamWithTheNextOneOpening()
        await theStreamBeingOpenedTakes(.terminate(callPeer, sid, .gone))
        await loseTheStream()

        await expectOnTheNextStream([.terminate(callPeer, sid, .gone), .finish(callPeer, sid, nil)])
        await coordinator.stop()
    }

    @Test func aHangUpOutlivesAnAttemptToReconnectThatFails() async {
        await talkToBob()
        await loseTheStream()
        port.openStream()

        let hangingUp = Task { await coordinator.calls.hangUp() }
        await theStreamBeingOpenedTakes(.terminate(callPeer, "c1", .success))
        await loseTheStream()
        await hangingUp.value

        await expectOnTheNextStream([.terminate(callPeer, "c1", .success), .finish(callPeer, "c1", nil)])
        await coordinator.stop()
    }

    @Test func leavingARoomsCallOutlivesAnAttemptToReconnectThatFails() async throws {
        let sid = try await joinTheRoomsCall()
        await loseTheStream()
        port.callSends = []
        port.openStream()

        let hangingUp = Task { await coordinator.calls.hangUp() }
        await theStreamBeingOpenedTakes(.groupTerminate(groupRoom, sid))
        await loseTheStream()
        await hangingUp.value

        await expectOnTheNextStream([.groupTerminate(groupRoom, sid)])
        await coordinator.stop()
    }

    /// The session is over on the server; only the finish is missing.
    @Test func aFinishLostWithTheStreamIsSentOnTheNextOne() async {
        await talkToBob()
        port.heldCallVerbs = ["terminate"]
        let hangingUp = Task { await coordinator.calls.hangUp() }
        await eventually { !port.heldCallSends.isEmpty }
        #expect(port.callSends == [.terminate(callPeer, "c1", .success)])
        port.heldCallVerbs = []
        port.callSends = []

        await loseTheStreamWithTheNextOneOpening()
        port.releaseCallSends()
        await hangingUp.value
        await loseTheStream()

        await expectOnTheNextStream([.finish(callPeer, "c1", nil)])
        await coordinator.stop()
    }

    @Test func aFinishThatFailsWhenTheHangUpIsSentAgainIsStillOwed() async {
        await talkToBob()
        await loseTheStream()
        port.callResults["terminate"] = false
        await coordinator.calls.hangUp()
        port.callSends = []
        port.callResults = ["finish": false]
        await bringTheStreamBack()
        await eventually { port.callSends.count == 2 }
        #expect(port.callSends == [.terminate(callPeer, "c1", .success), .finish(callPeer, "c1", nil)])
        await loseTheStream()
        port.callSends = []
        port.callResults = [:]

        await expectOnTheNextStream([.finish(callPeer, "c1", nil)])
        await coordinator.stop()
    }

    @Test func leavingARoomsCallDuringTheOutageTellsItsMixerOnTheNextStream() async throws {
        let sid = try await joinTheRoomsCall()
        await loseTheStream()
        port.callResults["groupPresence"] = false
        port.callResults["groupTerminate"] = false
        await coordinator.calls.hangUp()
        port.callSends = []
        port.callResults = [:]

        await bringTheStreamBack()
        await eventually { !port.callSends.isEmpty }

        #expect(port.callSends == [.groupTerminate(groupRoom, sid)])
        await coordinator.stop()
    }

    /// The room read our fresh join as someone in no call. If it will not
    /// hear otherwise we are in its call with nobody knowing, so we leave.
    @Test func aRoomsCallThatCannotBeAnnouncedAgainEnds() async throws {
        let sid = try await joinTheRoomsCall()
        await loseTheStream()
        port.callSends = []
        port.callResults["groupPresence"] = false

        await bringTheStreamBack()
        port.emit(.presence(ownPresence()))
        await clock.pass(.seconds(2))
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: sid, reason: .finished(.gone)))
        let announcement = CallSend.groupPresence(groupRoom, "alice", .init(state: .active(video: false)))
        #expect(port.callSends.filter { $0 == announcement }.count == 2)
        await coordinator.stop()
    }

    @Test func aRoomThatRefusesUsBackEndsItsCall() async throws {
        coordinator.onDemandRooms.insert(groupRoom)
        let sid = try await joinTheRoomsCall()
        await loseTheStream()

        await bringTheStreamBack()
        await eventually { port.joined == [groupRoom] }
        port.emit(.presence(refusal))
        await clock.pass(.seconds(2))
        // One more try, in case the room was only slow to forget our old seat.
        await eventually { port.joined == [groupRoom, groupRoom] }
        #expect(port.joined == [groupRoom, groupRoom])
        #expect(coordinator.calls.state.isEstablished)
        port.emit(.presence(refusal))
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: sid, reason: .finished(.gone)))
        await coordinator.stop()
    }

    @Test func aRoomIsNotAskedAgainWhileTheAppQuits() async throws {
        coordinator.onDemandRooms.insert(groupRoom)
        _ = try await joinTheRoomsCall()
        await loseTheStream()
        await bringTheStreamBack()
        await eventually { port.joined == [groupRoom] }
        port.emit(.presence(refusal))
        await eventually { clock.sleeps.contains(.seconds(2)) }

        port.heldCallVerbs = ["groupPresence", "groupTerminate"]
        var completed = false
        #expect(coordinator.beginCallTermination(timeout: .seconds(1)) { completed = true })
        await clock.pass(.seconds(2))
        for _ in 0..<20 { await Task.yield() }

        #expect(port.joined == [groupRoom])
        port.releaseCallSends()
        await eventually { completed }
        await coordinator.stop()
    }

    @Test func aStreamLostWhileTheRoomIsBeingRestoredDoesNotEndItsCall() async throws {
        coordinator.onDemandRooms.insert(groupRoom)
        _ = try await joinTheRoomsCall()
        await loseTheStream()

        await bringTheStreamBack()
        await eventually { port.joined == [groupRoom] }
        port.emit(.presence(refusal))
        await eventually { clock.sleeps.contains(.seconds(2)) }
        await loseTheStream()
        await clock.pass(.seconds(2))
        for _ in 0..<20 { await Task.yield() }

        #expect(coordinator.calls.state.isEstablished)
        #expect(port.joined == [groupRoom])
        await coordinator.stop()
    }

    private func accountKey(_ host: String, _ jid: BareJID) -> AccountKey {
        AccountKey(origin: URL(string: "https://\(host)")!, jid: jid)
    }

    private func bobRings() async {
        port.emit(.call(CallEvent(from: callPeer, sid: "c1", kind: .propose(callAudio))))
        await eventually { port.callSends == [.ringing(callPeer, "c1")] }
    }

    private func joinTheRoomsCall() async throws -> String {
        port.emit(.presence(ownPresence()))
        let joining = Task { await coordinator.calls.joinGroupCall(in: groupRoom, media: callAudio, nick: "alice") }
        await eventually { port.callSends.contains(.groupPresence(groupRoom, "alice", .init(state: .preparing))) }
        let sid = try #require(coordinator.calls.state.sid)
        port.emit(.presence(ownPresence(groupCall: .init(isPreparing: true, media: nil))))
        await eventually { port.callSends.contains(.groupInitiate(groupRoom, callOwn, sid, false)) }
        port.emit(.call(CallEvent(from: JID(parsing: "calls.waddle.test/mixer")!, sid: sid,
            kind: .sessionAccept(join: groupJoin, media: callAudio))))
        #expect(await joining.value)
        return sid
    }

    private func ownPresence(groupCall: GroupCallMarker? = nil) -> WirePresence {
        WirePresence(from: JID(parsing: "room@muc.waddle.test/alice")!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: callOwn, statusCodes: [110]), groupCall: groupCall)
    }

    private var refusal: WirePresence {
        WirePresence(from: JID(parsing: "room@muc.waddle.test/alice")!, kind: .error(condition: "conflict"))
    }

    private func bringTheStreamBack() async {
        port.emit(.connected)
        await eventually { coordinator.connection == .online }
    }

    /// The next stream says `endings`, and the one after it nothing more.
    private func expectOnTheNextStream(_ endings: [CallSend]) async {
        await bringTheStreamBack()
        await eventually { port.callSends.count >= endings.count }
        for _ in 0..<20 { await Task.yield() }
        #expect(port.callSends == endings)

        port.callSends = []
        await loseTheStream()
        await bringTheStreamBack()
        for _ in 0..<20 { await Task.yield() }
        #expect(port.callSends.isEmpty)
    }

    /// The app hears of the loss only once the core takes stanzas again.
    private func loseTheStreamWithTheNextOneOpening() async {
        port.emit(.disconnected)
        port.openStream()
        await eventually { if case .offline = coordinator.connection { true } else { false } }
        for _ in 0..<20 { await Task.yield() }
    }

    private func theStreamBeingOpenedTakes(_ send: CallSend) async {
        await eventually { port.openingCallSends?.contains { $0.send == send } == true }
        #expect(port.openingCallSends?.contains { $0.send == send } == true)
    }

    private func loseTheStream() async {
        port.emit(.disconnected)
        await eventually { if case .offline = coordinator.connection { true } else { false } }
    }
}

/// Runs out a call's waits on demand, so no test depends on how fast it runs.
@MainActor private final class OutageClock {
    /// Every wait asked for so far.
    private(set) var sleeps: [Duration] = []
    private var sleepers: [Int: AsyncStream<Void>.Continuation] = [:]

    var isIdle: Bool { sleepers.isEmpty }

    func sleep(_ duration: Duration) async throws {
        let (waiting, sleeper) = AsyncStream<Void>.makeStream()
        let id = sleeps.count
        sleeps.append(duration)
        sleepers[id] = sleeper
        defer { sleepers[id] = nil }
        for await _ in waiting { /* until `pass` or a cancellation ends the stream */ }
        try Task.checkCancellation()
    }

    /// Ends the oldest wait of this length, once there is one.
    func pass(_ duration: Duration, times: Int = 1) async {
        for _ in 0..<times {
            await eventually { oldest(duration) != nil }
            guard let id = oldest(duration) else {
                Issue.record("nothing waits \(duration)")
                return
            }
            sleepers.removeValue(forKey: id)?.finish()
        }
    }

    private func oldest(_ duration: Duration) -> Int? {
        sleepers.keys.filter { sleeps[$0] == duration }.min()
    }
}
