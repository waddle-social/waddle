import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

struct PeerStatusTextTests {
    private let voice = CallMedia(audio: true, video: false)
    private let video = CallMedia(audio: true, video: true)
    private let peer = jid("bob@waddle.test/phone")
    private let now = Date(timeIntervalSince1970: 2_000_000)

    private func directLine(
        state: CallState = .idle, elsewhere: [CallElsewhere] = [], isInCall: Bool = true
    ) -> String {
        PeerStatusText(availability: .away, status: "  Back soon  ", isInCall: isInCall).directLine(
            callWithPeer: DirectCallStatus(peer: peer.bare, state: state, elsewhere: elsewhere, now: now)
        )
    }

    @Test func incomingAndOutgoingCallsTakePriorityOverThePeerCallMark() {
        let incoming = IncomingCall(from: peer, sid: "incoming", media: video)
        let outgoing = OutgoingCall(to: peer.bare, sid: "outgoing", media: voice, isRinging: true)

        #expect(directLine(state: .incoming(incoming)) == "Incoming video call")
        #expect(directLine(state: .outgoing(outgoing)) == "Calling voice call")
    }

    @Test func acceptedCallsUseTheActiveLabelWhileTheSessionSetsUp() {
        let incoming = IncomingCall(from: peer, sid: "incoming", media: voice, isAccepting: true)
        let outgoing = OutgoingCall(to: peer.bare, sid: "outgoing", media: video, responder: peer)
        let join = CallJoin(url: "", room: "", identity: "", token: "")
        let active = ActiveCall(peer: peer, sid: "active", media: video, join: join)

        #expect(directLine(state: .incoming(incoming)) == "Voice call active")
        #expect(directLine(state: .outgoing(outgoing)) == "Video call active")
        #expect(directLine(state: .active(active)) == "Video call active")
    }

    @Test func acceptedCallsOnAnotherDeviceCanHaveUnknownMedia() {
        let known = CallElsewhere(sid: "known", peer: peer.bare, media: voice, since: now)
        let unknown = CallElsewhere(sid: "unknown", peer: peer.bare, media: nil, since: now)

        #expect(directLine(elsewhere: [known]) == "Voice call active")
        #expect(directLine(elsewhere: [unknown]) == "Call active")
    }

    @Test func unrelatedOrExpiredCallsFallBackToThePeersOwnCallMark() {
        let other = jid("ada@waddle.test/phone")
        let outgoing = OutgoingCall(to: other.bare, sid: "other", media: video)
        let elsewhere = CallElsewhere(sid: "other-device", peer: other.bare, media: video, since: now)
        let expired = CallElsewhere(
            sid: "expired", peer: peer.bare, media: voice, since: now.addingTimeInterval(-CallElsewhere.longestShown)
        )

        #expect(directLine(state: .outgoing(outgoing), elsewhere: [elsewhere, expired]) == "In a call")
        #expect(directLine(state: .ended(sid: "ended", reason: .rejected), isInCall: false) == "Away · Back soon")
    }

    @Test func directAndProfileKeepTheirExistingFreeToChatCopy() {
        let status = PeerStatusText(availability: .chat, status: "  ")

        #expect(status.directLine() == "Online")
        #expect(status.profileTitle == "Free to chat")
        #expect(status.statusMessage == nil)
    }

    @Test func theProfileKeepsStatusAndIdleSeparateFromTheCallTitle() {
        let idle = now.addingTimeInterval(-1_200)
        let status = PeerStatusText(availability: .away, status: "  Back soon  ", idleSince: idle, isInCall: true)

        #expect(status.profileTitle == "In a call")
        #expect(status.statusMessage == "Back soon")
        #expect(status.lastActiveLine != nil)
        #expect(PeerStatusText(availability: .offline, idleSince: idle).lastActiveLine == nil)
        #expect(PeerStatusText(availability: .offline, isInCall: true).directLine() == "Offline")
    }
}
