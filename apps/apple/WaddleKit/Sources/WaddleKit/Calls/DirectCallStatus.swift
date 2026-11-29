import Foundation

/// The DM header's description of a call between this account and the peer.
public struct DirectCallStatus {
    let text: String
    public let expiresAt: Date?

    public init?(peer: BareJID, state: CallState, elsewhere: [CallElsewhere], now: Date) {
        switch state {
        case .incoming(let call) where call.from.bare == peer:
            self.init(call.isAccepting ? .accepted : .incoming, media: call.media)
        case .outgoing(let call) where call.to == peer:
            self.init(call.responder == nil ? .outgoing : .accepted, media: call.media)
        case .active(let call) where call.peer.bare == peer:
            self.init(.accepted, media: call.media)
        default:
            guard let call = elsewhere.last(where: { $0.peer == peer && $0.isShown(at: now) }) else { return nil }
            self.init(.accepted, media: call.media, expiresAt: call.shownUntil)
        }
    }

    private enum Phase { case incoming, outgoing, accepted }

    private init(_ phase: Phase, media: CallMedia?, expiresAt: Date? = nil) {
        let kind = media.map { $0.video ? "video" : "voice" }
        switch phase {
        case .incoming:
            text = kind.map { "Incoming \($0) call" } ?? "Incoming call"
        case .outgoing:
            text = kind.map { "Calling \($0) call" } ?? "Calling"
        case .accepted:
            text = kind.map { "\($0.capitalized) call active" } ?? "Call active"
        }
        self.expiresAt = expiresAt
    }
}
