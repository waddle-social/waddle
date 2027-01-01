import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// A wait on a clock the test moves.
@MainActor private final class WaitFixture {
    let port = FakePort()
    let call = HeldCall(room: groupRoom, media: callVideo)
    var now = Date(timeIntervalSince1970: 1_800_000_000)
    var isBusy = false
    /// Calls handed on to be joined.
    var joined: [HeldCall] = []
    /// What a join does once it is handed on.
    var onJoin: @MainActor (WaitFixture) -> Void = { $0.wait.clear(for: groupRoom) }
    private(set) var pauses: [TimeInterval] = []
    private var sleeper: CheckedContinuation<Void, Never>?

    lazy var wait: CallWait = {
        let wait = CallWait(port: port, ownJID: { callOwn })
        wait.timing.now = { [weak self] in self?.now ?? .distantPast }
        wait.timing.sleep = { [weak self] pause in
            self?.pauses.append(pause)
            await withCheckedContinuation { self?.sleeper = $0 }
            try Task.checkCancellation()
        }
        wait.isBusy = { [weak self] in self?.isBusy ?? true }
        wait.join = { [weak self] call, isWanted in
            guard let self, isWanted() else { return }
            joined.append(call)
            onJoin(self)
        }
        return wait
    }()

    var phase: CallWait.Phase? { wait.held?.phase }
    var until: Date { now.addingTimeInterval(300) }

    /// The pause that runs is over, after `seconds` or its own length.
    func wake(after seconds: TimeInterval? = nil) async {
        await eventually { self.sleeper != nil }
        now += seconds ?? pauses.last ?? 0
        let waking = sleeper
        sleeper = nil
        waking?.resume()
    }

    func hold(answering answers: Result<KnockStatus, KnockRefusal>...) {
        port.knockAnswers = answers
        wait.hold(call)
    }

    func holdAndWait() async {
        hold(answering: .success(.waiting(until: until)))
        await eventually { self.phase == .waiting && self.sleeper != nil }
    }

    func notice(_ code: String, from room: BareJID = groupRoom, to device: JID = callOwn) -> Bool {
        wait.receive(CallServiceNotice(code: code, from: room, to: device, isBroadcast: false, text: "text"))
    }

    /// Ends every suspended pause, so no test leaves a task behind.
    func finish() {
        wait.clear()
        sleeper?.resume()
        sleeper = nil
    }
}

@MainActor @Suite("Call waiting room") struct CallWaitTests {
    @Test func beingLetInGoesStraightIntoTheCallWithTheSameMedia() async {
        let f = WaitFixture()
        f.hold(answering: .success(.waiting(until: f.until)))
        #expect(f.phase == .asking)
        #expect(f.wait.isWaiting(for: groupRoom))
        await eventually { f.phase == .waiting }
        #expect(f.notice("admission-granted"))
        await eventually { !f.joined.isEmpty }
        #expect(f.joined == [f.call])
        #expect(f.wait.held == nil)
        #expect(f.port.knockRequests == ["knock"])
        f.finish()
    }

    @Test(arguments: [
        ("admission-denied", CallWait.Phase.denied(nil)), ("admission-unanswered", .unanswered),
        ("admission-call-ended", .ended)
    ])
    func eachWayAWaitEndsHasItsOwnReason(code: String, phase: CallWait.Phase) async {
        let f = WaitFixture()
        await f.holdAndWait()
        #expect(f.notice(code))
        #expect(f.phase == phase)
        #expect(!f.wait.isWaiting(for: groupRoom))
        #expect(f.joined.isEmpty)
        f.finish()
    }

    @Test func aNoticeForAnotherRoomOrDeviceIsTakenButChangesNothing() async {
        let f = WaitFixture()
        await f.holdAndWait()
        #expect(f.notice("admission-granted", from: BareJID(parsing: "other@muc.waddle.test")!))
        #expect(f.notice("admission-granted", to: callPeer))
        #expect(!f.notice("muted-by-moderator"))
        #expect(f.phase == .waiting)
        #expect(f.joined.isEmpty)
        f.finish()
    }

    @Test func letInDuringAnotherCallOffersTheJoinInstead() async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.isBusy = true
        #expect(f.notice("admission-granted"))
        #expect(f.phase == .admitted)
        f.wait.joinAdmitted()
        #expect(f.joined.isEmpty)
        f.isBusy = false
        f.wait.joinAdmitted()
        await eventually { !f.joined.isEmpty }
        #expect(f.joined == [f.call])
        f.finish()
    }

    @Test func aJoinThatNeverStartsLeavesTheOffer() async {
        let f = WaitFixture()
        f.onJoin = { _ in /* The room did not take us back. */ }
        await f.holdAndWait()
        _ = f.notice("admission-granted")
        await eventually { f.phase == .admitted }
        #expect(f.phase == .admitted)
        f.finish()
    }

    /// The level may have been raised again: no endless knock and join.
    @Test func aJoinRefusedRightAfterAdmissionKnocksOnce() async {
        let f = WaitFixture()
        f.onJoin = { f in
            f.wait.clear(for: groupRoom)
            f.hold(answering: .success(.admitted))
        }
        await f.holdAndWait()
        _ = f.notice("admission-granted")
        await eventually { if case .failed = f.phase { true } else { false } }
        #expect(f.phase == .failed("We couldn’t join the call. Try again."))
        #expect(f.joined.count == 1)
        f.finish()
    }

    @Test func givingUpTakesTheKnockBackAndIgnoresItsAnswer() async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.wait.cancel()
        #expect(f.wait.held == nil)
        await eventually { f.port.knockRequests.contains("withdraw") }
        #expect(f.notice("admission-granted"))
        #expect(f.joined.isEmpty)
        f.finish()
    }

    @Test func dismissingTheReasonSendsNothing() async {
        let f = WaitFixture()
        await f.holdAndWait()
        _ = f.notice("admission-denied")
        f.wait.cancel()
        #expect(f.wait.held == nil)
        await Task.yield()
        #expect(f.port.knockRequests == ["knock"])
        f.finish()
    }

    @Test func aReconnectReadsTheWaitAndMovesItToTheNewStream() async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.wait.streamLost()
        #expect(f.phase == .waiting)
        f.wait.streamReady()
        await eventually { f.port.knockRequests.count == 3 }
        #expect(f.port.knockRequests == ["knock", "read", "knock"])
        #expect(f.phase == .waiting)
        f.finish()
    }

    @Test(arguments: [
        (KnockStatus.denied, CallWait.Phase?.some(.denied(nil))), (.expired, .some(.unanswered)), (.none, nil)
    ])
    func aReconnectTakesWhatTheRoomDecidedMeanwhile(status: KnockStatus, phase: CallWait.Phase?) async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.wait.streamLost()
        f.port.knockAnswers = [.success(status)]
        f.wait.streamReady()
        await eventually { f.phase != .waiting }
        #expect(f.phase == phase)
        #expect(f.port.knockRequests == ["knock", "read"])
        f.finish()
    }

    /// A locked call refuses to move the wait, and still holds it.
    @Test func aRoomThatWillNotMoveTheWaitIsAskedAgainLater() async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.wait.streamLost()
        f.port.knockAnswers = [.success(.waiting(until: f.until)), .failure(.refused("The call is locked.")), .success(.admitted)]
        f.wait.streamReady()
        await eventually { f.pauses.count == 2 }
        #expect(f.phase == .waiting)
        #expect(f.pauses.last == 30)
        f.finish()
    }

    @Test func givingUpWhileTheWaitIsReadDoesNotKnockAnew() async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.wait.streamLost()
        f.port.onKnockRequest = { if $0 == "read" { f.wait.cancel() } }
        f.wait.streamReady()
        await eventually { f.port.knockRequests.contains("withdraw") }
        #expect(f.port.knockRequests == ["knock", "read", "withdraw"])
        f.finish()
    }

    /// The answer may have gone to an earlier stream.
    @Test func aWaitThatShouldBeOverIsReadAgain() async {
        let f = WaitFixture()
        await f.holdAndWait()
        #expect(f.pauses == [305])
        f.port.knockAnswers = [.success(.expired)]
        await f.wake()
        await eventually { f.phase == .unanswered }
        #expect(f.port.knockRequests == ["knock", "read"])
        f.finish()
    }

    @Test func letInLongAfterTheWaitOffersTheJoin() async {
        let f = WaitFixture()
        await f.holdAndWait()
        f.now += 3_600
        _ = f.notice("admission-granted")
        #expect(f.phase == .admitted)
        #expect(f.joined.isEmpty)
        f.finish()
    }

    @Test func aRoomThatIsStillLoadingIsAskedFourMoreTimes() async {
        let f = WaitFixture()
        f.hold(answering: .failure(.unanswered))
        for _ in 0..<4 { await f.wake() }
        await eventually { f.phase != .asking }
        #expect(f.phase == .failed("We couldn’t ask to join. Try again."))
        #expect(f.pauses == [1, 2, 4, 8])
        f.port.knockAnswers = [.success(.waiting(until: f.until))]
        f.wait.askAgain()
        #expect(f.phase == .asking)
        await eventually { f.phase == .waiting }
        #expect(f.phase == .waiting)
        f.finish()
    }

    @Test(arguments: [
        (KnockRefusal.callEnded, CallWait.Phase.ended),
        (.deniedForCall, .denied("You can’t ask again during this call.")),
        (.askedTooOften, .failed("You’ve asked several times. Wait a few minutes, then try again.")),
        (.tooManyWaiting, .failed("Too many people are waiting right now. Try again in a moment.")),
        (.refused("A moderator locked this call."), .failed("A moderator locked this call.")),
        (.refused(nil), .failed("You can’t join this call."))
    ])
    func aRefusedKnockSaysWhy(refusal: KnockRefusal, phase: CallWait.Phase) async {
        let f = WaitFixture()
        f.hold(answering: .failure(refusal))
        await eventually { f.phase != .asking }
        #expect(f.phase == phase)
        #expect(f.pauses.isEmpty)
        f.finish()
    }
}

@MainActor @Suite("Joining a call that holds us") struct HeldJoinTests {
    /// The server answers a held person's marker with an error only, so
    /// neither an echo nor a Jingle answer ever comes.
    @Test func aRefusedMarkerStartsTheWaitWithoutMediaOrWaitingForAnEcho() async {
        let f = GroupFixture(timeout: .seconds(60))
        f.port.knockAnswers = [.success(.waiting(until: .distantFuture))]
        let joining = await f.begin()
        f.store.groupMarkerRefused(in: groupRoom, .knockRequired)
        #expect(await !joining.value)
        #expect(f.store.state == .idle)
        await eventually { f.store.wait.held?.phase == .waiting }
        #expect(f.store.wait.held == .init(call: HeldCall(room: groupRoom, media: callAudio), phase: .waiting))
        #expect(f.store.lastError == nil)
        #expect(f.port.callSends == [
            .groupPresence(groupRoom, "alice", .init(state: .preparing)), .groupPresence(groupRoom, "alice", .init(state: .left))
        ])
        f.store.clear()
        #expect(f.store.wait.held == nil)
    }

    @Test func aMixerThatAsksForAKnockStartsTheWaitToo() async {
        let f = GroupFixture()
        f.port.knockAnswers = [.success(.waiting(until: .distantFuture))]
        f.port.groupJoinRefusal = .knockRequired
        let joining = await f.toInitiate()
        #expect(await !joining.value)
        #expect(f.store.state == .idle)
        #expect(f.store.wait.isWaiting(for: groupRoom))
        f.store.clear()
    }

    @Test func aMarkerRefusedForAnotherReasonSaysSo() async {
        let f = GroupFixture(timeout: .seconds(60))
        let joining = await f.begin()
        f.store.groupMarkerRefused(in: groupRoom, .explained("A moderator locked this call."))
        #expect(await !joining.value)
        #expect(f.store.state == .ended(sid: "g1", reason: .refused("A moderator locked this call.")))
        #expect(f.store.wait.held == nil)
        f.store.clear()
    }

    @Test func aRefusedUpdateElsewhereLeavesTheJoinAlone() async {
        let f = GroupFixture()
        let joining = await f.begin()
        f.store.groupMarkerRefused(in: BareJID(parsing: "other@muc.waddle.test")!, .knockRequired)
        f.echo()
        await eventually { f.port.callSends.contains(.groupInitiate(groupRoom, callOwn, "g1", false)) }
        f.accept()
        #expect(await joining.value)
        f.store.clear()
    }

    @Test func aHeldJoinIsNotReportedAsAFailedCall() async {
        var reports: [CallLifecycleReport] = []
        let port = FakePort()
        let store = CallStore(
            port: port, ownJID: { callOwn }, ownBareJID: callOwn.bare, report: { reports.append($0) }, newSid: { "g1" })
        port.knockAnswers = [.success(.waiting(until: .distantFuture))]
        let joining = Task { await store.joinGroupCall(in: groupRoom, media: callAudio, nick: "alice") }
        await eventually { !port.callSends.isEmpty }
        store.groupMarkerRefused(in: groupRoom, .knockRequired)
        _ = await joining.value
        #expect(reports.map(\.setupOutcome) == [.proposed])
        store.clear()
    }

    /// From the refused marker to being in the call, through the session.
    @Test func aSessionGoesFromTheRefusedMarkerIntoTheCall() async {
        let port = FakePort()
        let session = SessionCoordinator(
            account: AccountIdentity(jid: callOwn.bare, nick: "alice", resource: callOwn.resource), port: port, handlesCalls: true)
        session.status.connection = .online
        session.handle(.presence(WirePresence(
            from: groupRoom.with(resource: "ali")!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: callOwn, statusCodes: [110]))))
        port.knockAnswers = [.success(.waiting(until: Date().addingTimeInterval(300)))]
        let joining = Task { await session.joinGroupCall(in: groupRoom, video: false) }
        await eventually { !port.callSends.isEmpty }
        session.handle(.presenceUpdateRefused(room: groupRoom, .knockRequired))
        #expect(await !joining.value)
        await eventually { session.calls.wait.held?.phase == .waiting }
        port.callSends = []
        var message = directMessage("You can join now", from: jid(groupRoom.description), to: callOwn, id: "granted")
        message.type = .normal
        message.callNotice = CallServiceNotice(
            code: "admission-granted", from: groupRoom, to: callOwn, isBroadcast: false, text: "You can join now")
        session.route(message)
        await eventually { !port.callSends.isEmpty }
        #expect(port.callSends.first == .groupPresence(groupRoom, "ali", .init(state: .preparing)))
        #expect(session.calls.wait.held == nil)
        #expect(session.directory.directConversations.isEmpty)
        session.calls.clear()
    }

    @Test func signingOutTakesTheKnockBack() async {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port, handlesCalls: true)
        session.start()
        port.knockAnswers = [.success(.waiting(until: Date().addingTimeInterval(300)))]
        session.calls.wait.hold(HeldCall(room: groupRoom, media: callAudio))
        await eventually { session.calls.wait.held?.phase == .waiting }
        await session.stop()
        #expect(port.knockRequests == ["knock", "withdraw"])
        #expect(session.calls.wait.held == nil)
    }
}
