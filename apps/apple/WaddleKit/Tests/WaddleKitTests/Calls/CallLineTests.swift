import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

/// Two accounts on one device, each with its own call slot and its own
/// stream, sharing the device's one line.
@MainActor @Suite("The device's call line") struct CallLineTests {
    private let line = CallLine()
    private let a = CallFixture(sid: { "a1" })
    private let b = CallFixture(sid: { "b1" })
    private let keyA = AccountKey(origin: URL(string: "https://a.example")!, jid: bare("me@a.example"))
    private let keyB = AccountKey(origin: URL(string: "https://b.example")!, jid: bare("me@b.example"))
    private let carol = JID(parsing: "carol@waddle.test/phone")!

    init() {
        a.port.presenceSubscribers = [callPeer.bare, carol.bare]
        b.port.presenceSubscribers = [callPeer.bare, carol.bare]
        line.connect(a.store, for: keyA)
        line.connect(b.store, for: keyB)
    }

    private func clear() {
        a.store.clear()
        b.store.clear()
    }

    private func drain(_ store: CallStore) async {
        var drained = false
        store.enqueue { drained = true }
        await eventually { drained }
    }

    @Test func nobodyHoldsAFreeLine() {
        #expect(line.holder == nil)
        #expect(!a.store.isLineBusy)
        #expect(!b.store.isLineBusy)
    }

    @Test func aRingingCallTakesTheLineForItsAccount() {
        b.store.handle(b.event(.propose(callAudio), sid: "c1"))

        #expect(line.holder == keyB)
        #expect(a.store.isLineBusy)
        #expect(!b.store.isLineBusy)
        clear()
    }

    /// One call at a time, as the web's one slot. Unlike the web, the
    /// account that was called sends nothing: its reject would stop its
    /// other devices ringing and show the caller that two accounts share
    /// this device. The same call's push must not ring here later either.
    @Test func aCallToAnotherAccountWhileTheLineIsTakenNeverRingsAndGetsNoAnswer() async {
        #expect(await a.store.startCall(to: callPeer.bare, media: callAudio))

        b.store.handle(b.event(.propose(callAudio), sid: "c2", from: carol))
        await drain(b.store)

        #expect(b.store.state == .idle)
        #expect(b.port.callSends.isEmpty)
        #expect(b.store.isFinished(sid: "c2"))
        #expect(!a.store.isFinished(sid: "c2"))
        #expect(a.port.callSends == [.propose(callPeer.bare, "a1", callAudio)])
        #expect(line.holder == keyA)
        clear()
    }

    @Test func aCallCannotBePlacedOnAnotherAccountWhileTheLineIsTaken() async {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))

        #expect(await b.store.startCall(to: carol.bare, media: callAudio) == false)

        #expect(b.store.state == .idle)
        #expect(b.port.callSends.isEmpty)
        clear()
    }

    @Test func aRoomCallCannotBeJoinedOnAnotherAccountWhileTheLineIsTaken() async {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))

        #expect(await b.store.joinGroupCall(in: groupRoom, media: callAudio, nick: "me") == false)

        #expect(b.store.state == .idle)
        #expect(b.port.groupCallMixerLookups.isEmpty)
        #expect(b.port.callSends.isEmpty)
        clear()
    }

    /// Joining asks the room's server for its call service first; the
    /// line can be taken while it answers.
    @Test func aRoomCallJoinGivesWayToACallThatTookTheLineWhileItWasLookingUp() async {
        b.port.groupCallMixerRequests.isHolding = true
        let joining = Task { await b.store.joinGroupCall(in: groupRoom, media: callAudio, nick: "me") }
        await eventually { !b.port.groupCallMixerLookups.isEmpty }

        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        b.port.groupCallMixerRequests.isHolding = false
        b.port.groupCallMixerRequests.release()

        #expect(await joining.value == false)
        #expect(b.store.state == .idle)
        #expect(b.port.callSends.isEmpty)
        #expect(line.holder == keyA)
        clear()
    }

    /// First come, first served: the account whose call came first keeps
    /// the line whichever account is shown.
    @Test func theFirstOfTwoCallsKeepsTheLine() async {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        b.store.handle(b.event(.propose(callAudio), sid: "c2", from: carol))

        #expect(line.holder == keyA)
        #expect(a.store.state == .incoming(IncomingCall(from: callPeer, sid: "c1", media: callAudio)))
        clear()
    }

    @Test func theLineIsFreeAgainWhenItsCallEnds() async {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        #expect(await a.store.declineIncoming())

        #expect(line.holder == nil)
        b.store.handle(b.event(.propose(callAudio), sid: "c3", from: carol))
        #expect(line.holder == keyB)
        #expect(b.store.state == .incoming(IncomingCall(from: carol, sid: "c3", media: callAudio)))
        clear()
    }

    /// A finished call still shown in its dock holds nothing.
    @Test func anEndedCallDoesNotHoldTheLine() {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        a.store.handle(a.event(.retract(reason: nil, tieBreak: false), sid: "c1"))

        #expect(a.store.state == .ended(sid: "c1", reason: .retracted))
        #expect(line.holder == nil)
        #expect(!b.store.isLineBusy)
        clear()
    }

    /// An account that left the device (signed out, paused) frees the line
    /// and is no longer asked.
    @Test func aDisconnectedAccountNeitherHoldsNorSeesTheLine() {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))

        line.disconnect(a.store, for: keyA)

        #expect(line.holder == nil)
        #expect(!b.store.isLineBusy)
        #expect(!a.store.isLineBusy)
        clear()
    }

    /// A session that replaced its account's is the one on the line; the
    /// old one going away later must not take the new one off.
    @Test func aReplacedSessionLeavingDoesNotDisconnectItsSuccessor() {
        let next = CallFixture(sid: { "n1" })
        line.connect(next.store, for: keyA)
        line.disconnect(a.store, for: keyA)

        next.store.handle(next.event(.propose(callAudio), sid: "c1"))

        #expect(line.holder == keyA)
        #expect(b.store.isLineBusy)
        next.store.clear()
        clear()
    }

    /// Within one account nothing changes: its own second call is still
    /// its own slot's business.
    @Test func anAccountsOwnBusySlotIsNotALineMatter() async {
        #expect(await a.store.startCall(to: callPeer.bare, media: callAudio))
        #expect(!a.store.isLineBusy)

        a.store.handle(a.event(.propose(callAudio), sid: "c2", from: carol))
        await eventually { a.port.callSends.count == 2 }

        #expect(a.port.callSends == [.propose(callPeer.bare, "a1", callAudio), .reject(carol, "c2", false)])
        #expect(!a.store.isFinished(sid: "c2"))
        clear()
    }

    /// A glare the other side wins ends our call and rings theirs. If
    /// another account's call took the line in between, theirs does not.
    @Test func aTieBreakLostAfterTheLineMovedOnDoesNotRing() async {
        #expect(await a.store.startCall(to: callPeer.bare, media: callAudio))
        a.store.handle(a.event(.propose(callAudio), sid: "glare"))
        a.store.handle(a.event(.reject(reason: .expired, tieBreak: true), sid: "a1"))
        #expect(a.store.state == .ended(sid: "a1", reason: .expired))

        b.store.handle(b.event(.propose(callAudio), sid: "c2", from: carol))
        await drain(a.store)

        #expect(line.holder == keyB)
        #expect(a.store.state == .ended(sid: "a1", reason: .expired))
        #expect(a.store.isFinished(sid: "glare"))
        clear()
    }

    // MARK: - A pushed call waiting for its proposal

    /// The system's screen already rings for the push's account: the line
    /// is its until the call arrives.
    @Test func aReservedLineIsBusyForEveryOtherAccount() async {
        line.reserve(for: keyB)

        #expect(a.store.isLineBusy)
        #expect(!b.store.isLineBusy)
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        #expect(await a.store.startCall(to: callPeer.bare, media: callAudio) == false)
        #expect(a.store.state == .idle)

        b.store.handle(b.event(.propose(callAudio), sid: "c2", from: carol))
        #expect(line.holder == keyB)
        clear()
    }

    @Test func aReleasedReservationFreesTheLine() {
        line.reserve(for: keyB)
        line.reserve(for: nil)

        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        #expect(line.holder == keyA)
        clear()
    }

    // MARK: - The call to show and ring for

    @Test func theLinesCallIsTheLiveOneWithItsAccount() {
        #expect(line.call == nil)
        b.store.handle(b.event(.propose(callAudio), sid: "c1"))

        #expect(line.call == .init(account: keyB, state: b.store.state))
        clear()
    }

    /// How a call ended is still told (the system's screen needs the
    /// reason) until it is dismissed.
    @Test func theLinesCallKeepsItsEndingUntilDismissed() {
        b.store.handle(b.event(.propose(callAudio), sid: "c1"))
        b.store.handle(b.event(.retract(reason: nil, tieBreak: false), sid: "c1"))

        #expect(line.call == .init(account: keyB, state: .ended(sid: "c1", reason: .retracted)))
        b.store.dismiss()
        #expect(line.call == nil)
        clear()
    }

    /// An older ending on another account is not what the line last had.
    @Test func anotherAccountsNewCallReplacesAnEnding() {
        a.store.handle(a.event(.propose(callAudio), sid: "c1"))
        a.store.handle(a.event(.retract(reason: nil, tieBreak: false), sid: "c1"))
        b.store.handle(b.event(.propose(callAudio), sid: "c2", from: carol))
        #expect(line.call == .init(account: keyB, state: b.store.state))

        b.store.handle(b.event(.retract(reason: nil, tieBreak: false), sid: "c2", from: carol))
        #expect(line.call == .init(account: keyB, state: .ended(sid: "c2", reason: .retracted)))
        clear()
    }
}
