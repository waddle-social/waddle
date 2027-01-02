import Foundation
import WaddleKit

extension FFIInbound {
    /// An update refusal changes neither the roster nor a pending join.
    /// Keep unclassified errors for the presence store's fallback.
    static func wirePresence(_ presence: WaddlePresence) -> WirePresence? {
        guard presence.mucErrorKind != .update, let from = jid(presence.from) else { return nil }
        return WirePresence(
            from: from,
            kind: WirePresence.Kind(wire: presence.presenceType, errorCondition: presence.errorCondition),
            show: presence.show,
            status: presence.status,
            hats: presence.hats.map { Hat(uri: $0.uri, title: $0.title) },
            occupant: occupant(presence),
            idleSince: date(presence.idleSince),
            groupCall: presence.muji.map { muji in
                GroupCallMarker(
                    isPreparing: muji.preparing,
                    media: muji.active ? CallMedia(audio: muji.audio, video: muji.video) : nil,
                    isHandRaised: presence.handRaised,
                    isMuted: presence.muted)
            },
            displayName: presence.displayName
        )
    }

    /// The room turned down an update of our presence. While we are joining
    /// its call, this is the only answer to our call marker.
    static func presenceUpdateRefused(_ presence: WaddlePresence) -> XmppEvent? {
        guard presence.mucErrorKind == .update, let room = jid(presence.from)?.bare else { return nil }
        return .presenceUpdateRefused(
            room: room, presence.knockRequired ? .knockRequired : groupCallRefusal(presence.errorText))
    }

    /// A refusal in the server's own words, when it gave any.
    static func groupCallRefusal(_ text: String?) -> GroupCallRefusal? {
        shownText(text).map(GroupCallRefusal.explained)
    }

    /// The room's server turned a join down: to let us in later, because the
    /// room keeps us out, or because the call or the server is full. Any other
    /// error is a failure, `service-unavailable` too: the server uses it for
    /// its own faults, with texts that are not meant for people.
    static func groupCallInitiation(failed error: any Error) -> GroupCallInitiation {
        switch error {
        case WaddleError.KnockRequired: .refused(.knockRequired)
        case WaddleError.Stanza("forbidden", let text), WaddleError.Stanza("resource-constraint", let text):
            groupCallRefusal(text).map(GroupCallInitiation.refused) ?? .failed
        default: .failed
        }
    }

    /// XEP-0045 `<x xmlns='…muc#user'/>` payload, present when any of its
    /// parts crossed the boundary.
    static func occupant(_ presence: WaddlePresence) -> WirePresence.Occupant? {
        let hasPayload = presence.mucAffiliation != nil
            || presence.mucRole != nil
            || presence.mucJid != nil
            || !presence.mucStatusCodes.isEmpty
            || presence.mucDestroyed
        guard hasPayload else { return nil }
        return WirePresence.Occupant(
            affiliation: presence.mucAffiliation.map(roomAffiliation),
            role: presence.mucRole.map(roomRole),
            realJID: jid(presence.mucJid),
            statusCodes: Set(presence.mucStatusCodes.map(Int.init)),
            roomDestroyed: presence.mucDestroyed
        )
    }

    static func roomAffiliation(_ affiliation: WaddleMucAffiliation) -> RoomAffiliation {
        switch affiliation {
        case .owner: return .owner
        case .admin: return .admin
        case .member: return .member
        case .none: return .none
        case .outcast: return .outcast
        }
    }

    static func roomRole(_ role: WaddleMucRole) -> RoomRole {
        switch role {
        case .moderator: return .moderator
        case .participant: return .participant
        case .visitor: return .visitor
        case .none: return .none
        }
    }
}
