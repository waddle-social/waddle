import Foundation
import WaddleKit

/// A bot the room declares, a XEP-0317 hat or a XEP-0045 standing shown
/// beside an author's name.
enum MessageRoleBadge: Hashable {
    case bot
    case hat(String)
    case owner
    case admin
    case moderator

    var title: String {
        switch self {
        case .bot: return "Bot"
        case let .hat(title): return title
        case .owner: return "Owner"
        case .admin: return "Admin"
        case .moderator: return "Mod"
        }
    }

    /// A hat wins; otherwise the strongest affiliation or role.
    static func of(_ occupant: Occupant?) -> MessageRoleBadge? {
        guard let occupant else { return nil }
        if let hat = occupant.hats.first(where: { !$0.title.isEmpty }) {
            return .hat(hat.title)
        }
        switch occupant.affiliation {
        case .owner: return .owner
        case .admin: return .admin
        case .member, .none, .outcast: break
        }
        return occupant.role == .moderator ? .moderator : nil
    }
}

/// Who wrote a row, as the row renders it.
struct MessageAuthor: Hashable {
    let name: String
    /// XEP-0392 input: the bare JID when known, else the nick.
    let colorKey: String
    /// The JID whose XEP-0084 avatar to show, when known.
    let avatarJID: BareJID?
    let badge: MessageRoleBadge?
    /// Set for a person on another server: the marker shown after the
    /// name (`DisplayNameStore.remoteMarker(of:)`).
    var remote: RemoteMarker?

    /// `occupant` is the room occupant for the row's nick, when present;
    /// `authorJID` is `SessionCoordinator.authorJID(of:)`; `isBot` is
    /// whether that JID is a bot the room declares. A bot's badge is the
    /// declaration, never its nick's occupant: a nick may have changed
    /// hands. `name` is `DisplayNameStore.authorName(of:)`; without it the
    /// row's stamped name, else its nick or localpart, shows. Callers that
    /// only need the name may omit all four.
    static func resolve(
        _ item: TimelineItem,
        occupant: Occupant?,
        authorJID: BareJID? = nil,
        isBot: Bool = false,
        name: String? = nil,
        remote: RemoteMarker? = nil
    ) -> MessageAuthor {
        let shown = name ?? item.authorName
        let name = shown.isEmpty ? "Unknown" : shown
        let badge: MessageRoleBadge?
        if !item.conversation.isRoom {
            badge = nil
        } else if isBot {
            badge = .bot
        } else {
            badge = MessageRoleBadge.of(occupant)
        }
        return MessageAuthor(
            name: name,
            colorKey: authorJID?.description ?? (item.authorLabel.isEmpty ? name : item.authorLabel),
            avatarJID: authorJID,
            badge: badge,
            remote: remote
        )
    }
}
