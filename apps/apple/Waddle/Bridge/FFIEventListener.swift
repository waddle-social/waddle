import Foundation
import WaddleKit

/// Receives `WaddleClient` callbacks on Rust's threads and republishes
/// them as typed `XmppEvent`s.
final class FFIEventListener: WaddleEventListener {
    private let continuation: AsyncStream<XmppEvent>.Continuation
    private let signals: FFISessionSignals
    private let linkPreviewMediaOrigin: URL?

    init(continuation: AsyncStream<XmppEvent>.Continuation, signals: FFISessionSignals, linkPreviewMediaOrigin: URL?) {
        self.continuation = continuation
        self.signals = signals
        self.linkPreviewMediaOrigin = linkPreviewMediaOrigin
    }

    func onEvent(event: WaddleClientEvent) {
        guard let translated = translate(event) else { return }
        continuation.yield(translated)
    }

    // Exhaustive by design: a new `WaddleClientEvent` variant is a compile
    // error here until the bridge decides how to surface it.
    private func translate(_ event: WaddleClientEvent) -> XmppEvent? {
        switch event {
        case .connected:
            signals.setConnected(true)
            return .connected
        case .disconnected:
            signals.setConnected(false)
            return .disconnected
        case let .message(message):
            if let room = FFIInbound.roomConfigurationChange(message) { return .roomConfigurationChanged(room) }
            return FFIInbound.wireMessage(message, mediaOrigin: linkPreviewMediaOrigin).map(XmppEvent.message)
        case let .presence(presence):
            return FFIInbound.wirePresence(presence).map(XmppEvent.presence)
        case .mamResult:
            // Pages come back from the fetch and search calls.
            return nil
        case let .mucInvitation(.invited(invitation)):
            guard let room = FFIInbound.bareJID(invitation.room),
                  let inviter = FFIInbound.jid(invitation.inviter) else { return nil }
            return .roomInvitation(RoomInvitation(
                room: room, inviter: inviter, reason: invitation.reason, password: invitation.password,
                continuation: invitation.continuation.map { .init(thread: $0.thread) }
            ))
        case .mucInvitation(.declined):
            return nil
        case let .blockListChanged(change):
            switch change {
            case let .blocked(jids):
                return .blockListChanged(.blocked(jids.compactMap(JID.init(parsing:))))
            case let .unblocked(jids):
                return .blockListChanged(.unblocked(jids.compactMap(JID.init(parsing:))))
            case .unblockedAll:
                return .blockListChanged(.unblockedAll)
            }
        case let .deliveryAcked(stanzaId):
            return .deliveryAcked(stanzaID: stanzaId)
        case let .deliveryFailed(stanzaId):
            return .deliveryFailed(stanzaID: stanzaId)
        case let .messageRejected(stanzaId, from, to):
            guard let sender = JID(parsing: from) else { return nil }
            let recipient = to.flatMap(JID.init(parsing:))
            guard to == nil || recipient != nil else { return nil }
            return .messageRejected(stanzaID: stanzaId, from: sender, to: recipient)
        case let .avatarChanged(jid, avatarId):
            // The core emits this only for a bare `from`; the strict parse
            // just refuses anything else rather than truncating it.
            guard let owner = FFIInbound.bareJID(jid) else { return nil }
            return .avatarChanged(jid: owner, id: avatarId)
        case let .statusPreferenceChanged(preference):
            return .presenceModeChanged(FFIInbound.presenceMode(preference))
        case let .activityChanged(jid, activity):
            guard let owner = FFIInbound.bareJID(jid) else { return nil }
            return .activityChanged(jid: owner, activity: activity.map(FFIInbound.activity))
        case let .call(event):
            return FFIInbound.callEvent(event).map(XmppEvent.call)
        case let .inboxPush(entry):
            return FFIInbound.inboxEntry(entry).map(XmppEvent.inboxPush)
        case .authenticationFailed:
            signals.setConnected(false)
            return .authenticationFailed
        case let .error(description):
            // Diagnostics stay at the logging boundary. Verbs that answer a
            // failure with an empty value consult the signal instead.
            signals.recordError()
            BridgeLog.error(description)
            return nil
        }
    }
}
