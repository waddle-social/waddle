import Foundation

/// One person on a room's member list: who they are, their role and
/// where they are now.
public struct MemberCard: Identifiable, Hashable, Sendable {
    /// Where someone is, as the member list says it in words.
    public enum Place: Hashable, Sendable, Comparable {
        /// In the room and available.
        case here
        /// In the room, away or extended away.
        case hereAway
        /// In the room, do not disturb.
        case hereBusy
        /// Not in the room but online.
        case elsewhere
        /// Not in the room and not online, or their presence is unknown.
        case notHere
    }

    public let name: String
    /// The occupant's nick, or an absent member's reserved nick.
    public let nick: String?
    public let jid: BareJID?
    public let affiliation: RoomAffiliation
    public let hats: [Hat]
    /// What the avatar's presence dot shows.
    public let availability: Availability
    public let place: Place

    /// The occupant's nick while they are here (one person can be in a
    /// room twice under two nicks), else their address.
    public var id: String {
        if isHere, let nick { return "nick:\(nick)" }
        if let jid { return "jid:\(jid)" }
        return "nick:\(nick ?? name)"
    }

    /// What the avatar's dot shows: nothing for someone who is not around.
    public var shownAvailability: Availability? {
        place == .notHere ? nil : availability
    }

    public var isHere: Bool {
        switch place {
        case .here, .hereAway, .hereBusy: return true
        case .elsewhere, .notHere: return false
        }
    }
}

extension MemberRoster {
    /// The room's member list: the people here now and, once the
    /// affiliation lists are loaded, everyone else, in `cardOrder`. Bots
    /// are left out; they list apart, from `RoomBotStore`. Each card is
    /// named by display name (the one presence carries, else
    /// `displayName`'s for the real JID), else by nick or localpart.
    public static func cards(
        present occupants: [Occupant],
        members: [RoomMember]?,
        contacts: [BareJID: PresenceStore.ContactPresence],
        displayName: (BareJID) -> String? = { _ in nil }
    ) -> [MemberCard] {
        let here = presentCards(occupants, displayName: displayName)
        let away = (members ?? [])
            .filter { !isPresent($0, among: occupants) }
            .map { member in
                let availability = contacts[member.jid]?.availability ?? .offline
                return MemberCard(
                    name: displayName(member.jid) ?? Self.displayName(of: member),
                    nick: member.nick,
                    jid: member.jid,
                    affiliation: member.affiliation,
                    hats: [],
                    availability: availability,
                    place: member.affiliation != .outcast && availability.isOnline ? .elsewhere : .notHere
                )
            }
        return (here + away).sorted(by: cardOrder)
    }

    /// How many members the list holds: the banned are listed, after a ban
    /// made here, but are not members.
    public static func memberCount(_ cards: [MemberCard]) -> Int {
        cards.filter { $0.affiliation != .outcast }.count
    }

    /// Android `MembersViewModel` order: where they are (here, here away,
    /// here busy, around, not here), then owners, admins, members, others,
    /// the banned, then name.
    private static func cardOrder(_ lhs: MemberCard, _ rhs: MemberCard) -> Bool {
        if lhs.place != rhs.place { return lhs.place < rhs.place }
        if lhs.affiliation != rhs.affiliation { return lhs.affiliation < rhs.affiliation }
        return lhs.name.localizedCaseInsensitiveCompare(rhs.name) == .orderedAscending
    }

    private static func presentCards(_ occupants: [Occupant], displayName: (BareJID) -> String?) -> [MemberCard] {
        occupants
            .filter { !$0.isBot }
            .map { occupant in
                MemberCard(
                    name: occupant.displayName ?? occupant.realJID.flatMap(displayName) ?? occupant.nick,
                    nick: occupant.nick,
                    jid: occupant.realJID,
                    affiliation: occupant.affiliation,
                    hats: occupant.hats,
                    availability: occupant.availability,
                    place: place(here: occupant.availability)
                )
            }
    }

    private static func place(here availability: Availability) -> MemberCard.Place {
        switch availability {
        case .away, .extendedAway: return .hereAway
        case .doNotDisturb: return .hereBusy
        case .available, .chat, .offline: return .here
        }
    }
}
