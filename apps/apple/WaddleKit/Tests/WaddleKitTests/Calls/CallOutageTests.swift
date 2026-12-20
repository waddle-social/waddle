import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// Media runs over LiveKit, so a call outlives the XMPP stream it was set up
/// on for as long as its media does. One rule with the web and Android.
@MainActor @Suite("Calls during an XMPP outage") struct CallOutageTests {
    private let port = FakePort()
    private let media = RecordingCallMedia()
    private let coordinator: SessionCoordinator

    init() {
        coordinator = SessionCoordinator(
            account: AccountIdentity(jid: callOwn.bare, nick: "alice", resource: callOwn.resource),
            port: port, handlesCalls: true, callMedia: media)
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
        coordinator.calls.outageTiming.mediaGrace = .milliseconds(20)
        await talkToBob()

        await loseTheStream()
        // Well past the wait for media.
        try? await Task.sleep(for: .milliseconds(200))

        #expect(coordinator.calls.state.isEstablished)
        #expect(media.calls == [.connect(callJoin, callAudio)])
        #expect(port.callSends.isEmpty)
        await coordinator.stop()
    }

    /// The other side's hang-up cannot reach us, so the microphone must not
    /// stay open for as long as the app keeps trying to reconnect.
    @Test func aCallEndsWhenTheStreamHasBeenGoneForTooLong() async {
        coordinator.calls.outageTiming = CallOutageTiming(mediaGrace: .milliseconds(20), limit: .milliseconds(60))
        await talkToBob()

        await loseTheStream()
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        await eventually { media.calls.last == .disconnect }
        #expect(media.calls.last == .disconnect)
        await coordinator.stop()
    }

    @Test func aStreamThatComesBackCallsTheLimitOff() async {
        coordinator.calls.outageTiming = CallOutageTiming(mediaGrace: .milliseconds(20), limit: .milliseconds(300))
        await talkToBob()

        await loseTheStream()
        port.emit(.connected)
        await eventually { coordinator.connection == .online }
        try? await Task.sleep(for: .milliseconds(500))

        #expect(coordinator.calls.state.isEstablished)
        await coordinator.stop()
    }

    /// Every failed attempt to reconnect reports the stream lost again.
    @Test func failedReconnectsDoNotStartTheLimitOver() async {
        coordinator.calls.outageTiming = CallOutageTiming(mediaGrace: .milliseconds(20), limit: .milliseconds(400))
        await talkToBob()

        let lost = ContinuousClock.now
        while coordinator.calls.state.isLive, ContinuousClock.now - lost < .seconds(3) {
            port.emit(.disconnected)
            try? await Task.sleep(for: .milliseconds(50))
        }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        await coordinator.stop()
    }

    @Test func aCallWhoseMediaNeverConnectsEndsAfterTheGrace() async {
        coordinator.calls.outageTiming.mediaGrace = .milliseconds(50)
        media.holdConnect = true
        await talkToBob()

        await loseTheStream()
        await eventually { !coordinator.calls.state.isLive }

        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .finished(.gone)))
        media.releaseConnect()
        await coordinator.stop()
    }

    @Test func aCallWhoseMediaIsStillReconnectingAfterTheGraceEnds() async {
        coordinator.calls.outageTiming.mediaGrace = .milliseconds(50)
        await talkToBob()
        await eventually { media.onPhaseChange != nil }

        await loseTheStream()
        media.onPhaseChange?(.reconnecting)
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

    /// A reject would also stop the account's other devices ringing.
    @Test func aCallStillRingingIsDroppedWithoutAWord() async {
        port.emit(.call(CallEvent(from: callPeer, sid: "c1", kind: .propose(callAudio))))
        await eventually { port.callSends == [.ringing(callPeer, "c1")] }

        await loseTheStream()
        #expect(coordinator.calls.state == .ended(sid: "c1", reason: .error))
        port.emit(.connected)
        await eventually { coordinator.connection == .online }
        for _ in 0..<20 { await Task.yield() }

        #expect(port.callSends == [.ringing(callPeer, "c1")])
        await coordinator.stop()
    }

    @Test func anotherAccountsOutageLeavesThisCallAlone() async {
        coordinator.calls.outageTiming = CallOutageTiming(mediaGrace: .milliseconds(20), limit: .milliseconds(40))
        await talkToBob()
        let otherPort = FakePort()
        let other = SessionCoordinator(
            account: AccountIdentity(jid: BareJID(parsing: "me@b.example")!, nick: "me", resource: "r"),
            port: otherPort, handlesCalls: true, callMedia: RecordingCallMedia())
        other.calls.outageTiming = CallOutageTiming(mediaGrace: .milliseconds(20), limit: .milliseconds(40))
        let line = CallLine()
        line.connect(coordinator.calls, for: AccountKey(origin: URL(string: "https://a.example")!, jid: callOwn.bare))
        line.connect(other.calls, for: AccountKey(origin: URL(string: "https://b.example")!, jid: BareJID(parsing: "me@b.example")!))
        other.start()

        otherPort.emit(.disconnected)
        otherPort.emit(.authenticationFailed)
        await eventually { other.connection == .authenticationFailed }
        try? await Task.sleep(for: .milliseconds(200))

        #expect(coordinator.calls.state.isEstablished)
        #expect(media.calls == [.connect(callJoin, callAudio)])
        #expect(port.callSends.isEmpty)
        await other.stop()
        await coordinator.stop()
    }

    private func loseTheStream() async {
        port.emit(.disconnected)
        await eventually { if case .offline = coordinator.connection { true } else { false } }
    }
}
