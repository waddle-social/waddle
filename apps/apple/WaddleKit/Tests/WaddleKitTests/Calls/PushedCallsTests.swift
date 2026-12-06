import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

/// A device with two accounts, the system's call screen, and pushes.
@MainActor private final class PushDevice {
    let keyA = AccountKey(origin: URL(string: "https://a.example")!, jid: bare("me@a.example"))
    let keyB = AccountKey(origin: URL(string: "https://b.example")!, jid: bare("me@b.example"))
    /// Push node -> the account registered for it.
    var owners: [String: AccountKey] = [:]
    /// The sessions that are up.
    var sessions: [AccountKey: CallFixture] = [:]
    /// What bringing an account up answers; a session that is up wins.
    var answers: [AccountKey: PushedCalls.Slot] = [:]
    var unknownOwnerAnswer = PushedCalls.Slot.gone
    /// Accounts asked to come up, in order.
    var asked: [AccountKey?] = []
    /// What the system's screen was told: `sid` or `sid!` when an answer is cancelled.
    var expired: [String] = []
    /// An answer given on the system's screen still waits for the call.
    var isAnswerPending = false
    var waitingLog: [[AccountKey]] = []
    private(set) var pushed: PushedCalls!

    init() {
        owners = ["node-a": keyA, "node-b": keyB]
        pushed = PushedCalls(
            hooks: .init(
                owner: { [unowned self] in owners[$0.node] },
                slot: { [unowned self] key in
                    asked.append(key)
                    guard let key else { return unknownOwnerAnswer }
                    if let session = sessions[key] { return .ready(session.store) }
                    return answers[key] ?? .unavailable
                },
                current: { [unowned self] in sessions[$0]?.store },
                expire: { [unowned self] sid, cancelling in
                    expired.append(cancelling ? "\(sid)!" : sid)
                    return isAnswerPending && !cancelling
                },
                waitingChanged: { [unowned self] in waitingLog.append(pushed.waiting) }
            ),
            retry: .milliseconds(10))
    }

    func push(sid: String = "c1", node: String = "node-b", expiresIn seconds: TimeInterval = 600) -> CallPush {
        CallPush(userInfo: [
            "waddle": [
                "v": 1, "class": "call", "conversation": callPeer.bare.description, "item": "i", "node": node,
                "call": ["sid": sid, "video": false, "expires": Date.now.addingTimeInterval(seconds).timeIntervalSince1970],
            ] as [String: Any],
        ])!
    }

    /// The owning account's stream delivers the call, and its slot says so.
    func propose(_ sid: String = "c1", to key: AccountKey) {
        guard let session = sessions[key] else { return }
        session.store.handle(session.event(.propose(callAudio), sid: sid))
        pushed.slotChanged(session.store, for: key)
    }

    func clear() { sessions.values.forEach { $0.store.clear() } }
}

@MainActor @Suite("Pushed calls") struct PushedCallsTests {
    private let device = PushDevice()

    @Test func aPushWaitsOnTheAccountItWasSentToWhicheverIsShown() async {
        device.sessions[device.keyA] = CallFixture()
        device.sessions[device.keyB] = CallFixture()

        device.pushed.received(device.push(node: "node-b"))
        await eventually { !device.asked.isEmpty }

        #expect(device.asked == [device.keyB])
        #expect(device.pushed.waiting == [device.keyB])
        #expect(device.pushed.account(for: "c1") == device.keyB)
        #expect(device.expired.isEmpty)
        device.clear()
    }

    @Test func theProposalOnItsAccountsSlotAdoptsThePush() async {
        device.sessions[device.keyB] = CallFixture()
        device.pushed.received(device.push())
        await eventually { !device.asked.isEmpty }

        device.propose(to: device.keyB)

        #expect(device.pushed.waiting.isEmpty)
        #expect(device.pushed.account(for: "c1") == nil)
        #expect(device.expired.isEmpty)
        #expect(device.sessions[device.keyB]?.store.state.sid == "c1")
        device.clear()
    }

    /// Another account's slot filling says nothing about this push.
    @Test func aCallOnAnotherAccountDoesNotAdoptThePush() async {
        device.sessions[device.keyA] = CallFixture()
        device.sessions[device.keyB] = CallFixture()
        device.pushed.received(device.push(node: "node-b"))
        await eventually { !device.asked.isEmpty }

        device.propose("c1", to: device.keyA)

        #expect(device.pushed.waiting == [device.keyB])
        device.clear()
    }

    @Test func aSessionThatIsNotAvailableYetIsAskedAgainUntilItIs() async {
        device.pushed.received(device.push())
        await eventually { device.asked.count >= 3 }
        #expect(device.expired.isEmpty)

        device.sessions[device.keyB] = CallFixture()
        let asks = device.asked.count
        await eventually { device.asked.count > asks }
        try? await Task.sleep(for: .milliseconds(100))

        // Asked once more, found ready, and not again.
        #expect(device.asked.count == asks + 1)
        #expect(device.pushed.waiting == [device.keyB])
        #expect(device.expired.isEmpty)
        device.clear()
    }

    @Test func aPushForAnAccountThatMustSignInAgainLeavesTheScreenWithItsAnswer() async {
        device.answers[device.keyB] = .gone

        device.pushed.received(device.push())
        await eventually { !device.expired.isEmpty }

        #expect(device.expired == ["c1!"])
        #expect(device.pushed.waiting.isEmpty)
    }

    /// Never guessed: a node no account, or more than one, registered.
    @Test func aPushNobodyOwnsLeavesTheScreen() async {
        device.pushed.received(device.push(node: "stranger"))
        await eventually { !device.expired.isEmpty }

        #expect(device.asked == [nil])
        #expect(device.expired == ["c1!"])
        #expect(device.pushed.account(for: "c1") == nil)
    }

    /// An install from before accounts: its account appears once restored.
    @Test func aPushWhoseOwnerAppearsDuringTheWaitIsThenItsAccounts() async {
        device.unknownOwnerAnswer = .unavailable
        device.pushed.received(device.push(node: "legacy"))
        await eventually { device.asked.count >= 2 }
        #expect(device.pushed.waiting.isEmpty)

        device.sessions[device.keyB] = CallFixture()
        device.owners["legacy"] = device.keyB
        await eventually { device.pushed.waiting == [device.keyB] }

        #expect(device.asked.last == device.keyB)
        #expect(device.expired.isEmpty)
        device.clear()
    }

    @Test func aPushLeavesTheScreenAtItsDeadline() async {
        device.sessions[device.keyB] = CallFixture()
        device.pushed.received(device.push(expiresIn: 0.2))

        await eventually { !device.expired.isEmpty }

        #expect(device.expired == ["c1"])
        #expect(device.pushed.waiting.isEmpty)
        device.clear()
    }

    /// The person tapped Answer just before the deadline: the push stays
    /// until that answer settles, so it can still be declined.
    @Test func anAnswerStillPendingAtTheDeadlineKeepsThePush() async {
        device.sessions[device.keyB] = CallFixture()
        device.isAnswerPending = true
        device.pushed.received(device.push(expiresIn: 0.2))
        await eventually { !device.expired.isEmpty }

        #expect(device.pushed.waiting == [device.keyB])

        device.isAnswerPending = false
        let told = device.expired.count
        device.pushed.expire(sid: "c1")
        #expect(device.expired.count == told + 1)
        #expect(Set(device.expired) == ["c1"])
        #expect(device.pushed.waiting.isEmpty)
        device.clear()
    }

    /// A deadline that passes once the call is in the slot ends nothing.
    @Test func theDeadlineOfAnAdoptedCallTellsTheScreenNothing() async {
        let session = CallFixture()
        device.sessions[device.keyB] = session
        device.pushed.received(device.push())
        await eventually { !device.asked.isEmpty }
        // The slot filled, and nobody said so yet.
        session.store.handle(session.event(.propose(callAudio), sid: "c1"))

        device.pushed.expire(sid: "c1")

        #expect(device.expired.isEmpty)
        #expect(device.pushed.waiting.isEmpty)
        device.clear()
    }

    @Test func aDeclineBeforeTheSessionIsCarriedOutWhenItStarts() async {
        device.pushed.received(device.push())
        #expect(device.pushed.ended(sid: "c1", declined: true))
        #expect(device.pushed.waiting.isEmpty)
        #expect(device.pushed.isFinished(sid: "c1"))

        let session = CallFixture()
        device.sessions[device.keyB] = session
        device.pushed.started(session.store, for: device.keyB)
        session.store.handle(session.event(.propose(callAudio), sid: "c1"))
        await eventually { !session.port.callSends.isEmpty }

        #expect(session.store.state == .idle)
        #expect(session.port.callSends == [.reject(callPeer, "c1", false)])
        device.clear()
    }

    /// Only the account the push was sent to carries its decline out.
    @Test func anotherAccountsSessionDoesNotCarryTheDeclineOut() async {
        device.pushed.received(device.push(node: "node-b"))
        device.pushed.ended(sid: "c1", declined: true)

        let other = CallFixture()
        device.sessions[device.keyA] = other
        device.pushed.started(other.store, for: device.keyA)

        #expect(!other.store.isFinished(sid: "c1"))
        device.clear()
    }

    @Test func aDeclineWithTheSessionUpGoesStraightToItsSlot() async {
        let session = CallFixture()
        device.sessions[device.keyB] = session
        device.pushed.received(device.push())

        device.pushed.ended(sid: "c1", declined: true)
        session.store.handle(session.event(.propose(callAudio), sid: "c1"))
        await eventually { !session.port.callSends.isEmpty }

        #expect(session.store.state == .idle)
        #expect(session.port.callSends == [.reject(callPeer, "c1", false)])
        device.clear()
    }

    /// Dropped by the system, not declined: finished here, no reject.
    @Test func anEndingThatIsNotADeclineOnlyFinishesTheCall() async {
        device.pushed.received(device.push())
        device.pushed.ended(sid: "c1", declined: false)

        let session = CallFixture()
        device.sessions[device.keyB] = session
        device.pushed.started(session.store, for: device.keyB)
        session.store.handle(session.event(.propose(callAudio), sid: "c1"))
        var drained = false
        session.store.enqueue { drained = true }
        await eventually { drained }

        #expect(session.store.isFinished(sid: "c1"))
        #expect(session.store.state == .idle)
        #expect(session.port.callSends.isEmpty)
        device.clear()
    }

    @Test func endingACallNoPushWaitsForIsNotThisModulesBusiness() {
        #expect(device.pushed.ended(sid: "c9", declined: true) == false)
        #expect(!device.pushed.isFinished(sid: "c9"))
    }

    /// The stream says the call is over before it ever rang here.
    @Test func aCallFinishedOnTheStreamLeavesTheScreenWithItsAnswer() async {
        let session = CallFixture()
        device.sessions[device.keyB] = session
        device.pushed.received(device.push())
        await eventually { !device.asked.isEmpty }

        session.store.markFinished(sid: "c1")
        device.pushed.slotChanged(session.store, for: device.keyB)

        #expect(device.expired == ["c1!"])
        #expect(device.pushed.waiting.isEmpty)
        device.clear()
    }

    @Test func aPushWhoseAccountIsAlreadyOnAnotherCallLeavesTheScreen() async {
        let session = CallFixture(sid: { "other" })
        device.sessions[device.keyB] = session
        #expect(await session.store.startCall(to: bare("carol@waddle.test"), media: callAudio))

        device.pushed.received(device.push())
        await eventually { !device.expired.isEmpty }

        #expect(device.expired == ["c1"])
        #expect(device.pushed.waiting.isEmpty)
        device.clear()
    }

    /// The device's line is another account's: the proposal will find it
    /// taken, so nothing is left to wait for.
    @Test func aPushWhoseLineIsAnotherAccountsLeavesTheScreen() async {
        let line = CallLine()
        let busy = CallFixture(sid: { "other" })
        let session = CallFixture()
        line.connect(busy.store, for: device.keyA)
        line.connect(session.store, for: device.keyB)
        device.sessions[device.keyB] = session
        #expect(await busy.store.startCall(to: bare("carol@waddle.test"), media: callAudio))

        device.pushed.received(device.push(node: "node-b"))
        await eventually { !device.expired.isEmpty }

        #expect(device.expired == ["c1"])
        #expect(device.pushed.waiting.isEmpty)
        busy.store.clear()
        device.clear()
    }

    @Test func anAccountLeavingTheDeviceTakesItsPushesOffTheScreen() async {
        device.sessions[device.keyB] = CallFixture()
        device.pushed.received(device.push())
        await eventually { !device.asked.isEmpty }

        device.pushed.forget(device.keyA)
        #expect(device.expired.isEmpty)
        device.pushed.forget(device.keyB)

        #expect(device.expired == ["c1!"])
        #expect(device.pushed.waiting.isEmpty)
        device.clear()
    }

    /// The accounts held connected and the line's reservation follow this.
    @Test func whoIsWaitedOnIsAnnouncedAsItChanges() async {
        device.sessions[device.keyB] = CallFixture()
        device.pushed.received(device.push())
        await eventually { !device.asked.isEmpty }
        device.propose(to: device.keyB)

        #expect(device.waitingLog == [[device.keyB], []])
        device.clear()
    }

    @Test func aSecondPushForTheSameCallIsTheSameWait() async {
        device.sessions[device.keyB] = CallFixture()
        let push = device.push()
        device.pushed.received(push)
        device.pushed.received(push)
        await eventually { !device.asked.isEmpty }
        try? await Task.sleep(for: .milliseconds(50))

        #expect(device.asked == [device.keyB])
        device.clear()
    }
}
