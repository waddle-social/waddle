import Foundation
import Observation

/// A room occupant as its presence describes it.
public struct Occupant: Hashable, Sendable, Identifiable {
    public var id: String { nick }
    public let nick: String
    public let availability: Availability
    public let status: String?
    public let affiliation: RoomAffiliation
    public let role: RoomRole
    public let realJID: BareJID?
    public let hats: [Hat]
    /// The display name the room stamped on the presence (XEP-0172).
    public let displayName: String?

    public init(
        nick: String,
        availability: Availability,
        status: String?,
        affiliation: RoomAffiliation,
        role: RoomRole,
        realJID: BareJID?,
        hats: [Hat],
        displayName: String? = nil
    ) {
        self.nick = nick
        self.availability = availability
        self.status = status
        self.affiliation = affiliation
        self.role = role
        self.realJID = realJID
        self.hats = hats
        self.displayName = DisplayNames.clean(displayName)
    }

    /// How the occupant is shown: its display name, else its nick. The
    /// nick is the room's address for it, not a name to show when the
    /// room said one.
    public var name: String { displayName ?? DisplayNames.handle(nick) }

    /// Extension bots wear the server-assigned bot hat; they refuse DMs.
    public var isBot: Bool {
        hats.contains { $0.uri == Hat.botURI }
    }

    /// XEP-0045 §5: moderators and admins/owners may moderate messages.
    public var canModerate: Bool {
        role == .moderator || affiliation == .owner || affiliation == .admin
    }
}

/// Contact availability (1:1) and room occupants (MUC).
@MainActor
@Observable
public final class PresenceStore {
    /// Bare JID → best-known availability across resources.
    public private(set) var contacts: [BareJID: ContactPresence] = [:]
    /// Rooms whose self-presence (status 110) has arrived.
    public private(set) var joinedRooms: Set<BareJID> = []
    /// Room → the nick our self-presence (status 110) carries: the one the
    /// room actually gave us, which may differ from the configured one
    /// (status 210).
    public private(set) var selfNicks: [BareJID: String] = [:]
    /// Bare JID → what they last said they are doing (XEP-0108), heard on
    /// this stream or looked up. A call's activity is forgotten when they
    /// go offline, and everything on a new stream: a call that ended while
    /// the stream was down sends nothing on the next one.
    public private(set) var activities: [BareJID: UserActivity] = [:]

    /// Who is in each room, observed room by room: there is a message row
    /// for every loaded message, and each reads its author's occupant, so
    /// a change in one room must not reach the readers of another. A
    /// room's roster is made when first read or written and then kept,
    /// emptied when we leave: whoever read it while it was empty is still
    /// reading that one when the room fills again.
    private typealias Roster = ObservedDictionary<String, Occupant>
    @ObservationIgnored private var rosters: [BareJID: Roster] = [:]
    @ObservationIgnored private var resources: [BareJID: [String: ContactPresence]] = [:]
    @ObservationIgnored private var roomJoinWaiters: [BareJID: GroupCallWaiter<RoomJoinAnswer>] = [:]
    /// Counts changes to `activities`, so a lookup can tell whether one
    /// came after it began.
    @ObservationIgnored private var activityClock = 0
    @ObservationIgnored private var activityChangedAt: [BareJID: Int] = [:]
    @ObservationIgnored private var activitiesClearedAt = 0
    @ObservationIgnored private let roomJIDs: @MainActor (BareJID) -> Bool

    /// `isRoom` tells a MUC occupant presence from a contact presence.
    public init(isRoom: @escaping @MainActor (BareJID) -> Bool) {
        self.roomJIDs = isRoom
    }

    public struct ContactPresence: Hashable, Sendable {
        public let availability: Availability
        public let status: String?
        public let idleSince: Date?

        public init(availability: Availability, status: String?, idleSince: Date?) {
            self.availability = availability
            self.status = status
            self.idleSince = idleSince
        }
    }

    public enum Update: Equatable, Sendable {
        case contact
        case occupant(room: BareJID)
        /// Our own join completed.
        case joined(room: BareJID)
        /// We left or were removed.
        case left(room: BareJID)
        /// The room's owner deleted it, which removed us (XEP-0045 §10.9).
        case destroyed(room: BareJID)
        /// The room rejected the join.
        case joinFailed(room: BareJID, condition: String?)
        /// The room rejected a presence update while we were seated.
        case updateRejected
        case ignored
    }

    @discardableResult
    public func apply(_ presence: WirePresence, knownRoom: Bool = false) -> Update {
        let bare = presence.from.bare
        if presence.occupant != nil || knownRoom || joinedRooms.contains(bare) || roomJIDs(bare) {
            return applyOccupant(presence, room: bare)
        }
        return applyContact(presence, bare: bare)
    }

    /// The occupants of `room` by nick; empty for a room we are not in.
    public func occupants(in room: BareJID) -> [String: Occupant] {
        roster(of: room).all
    }

    public func occupant(named nick: String, in room: BareJID) -> Occupant? {
        roster(of: room)[nick]
    }

    public func availability(of jid: BareJID) -> Availability {
        contacts[jid]?.availability ?? .offline
    }

    /// Whether someone is in a call (ADR-010): their activity shows one and
    /// they are online. A device that goes away without ending its call
    /// leaves the mark on their account.
    public func isInCall(_ jid: BareJID) -> Bool {
        availability(of: jid).isOnline && activities[jid]?.showsACall == true
    }

    /// Where `activities` stands for `jid`, for `activityLookedUp`.
    func activityStamp(of jid: BareJID) -> Int {
        max(activityChangedAt[jid] ?? 0, activitiesClearedAt)
    }

    /// What a lookup that began at `stamp` read. A lookup can teach an
    /// activity but never clears one: the core answers an activity request
    /// that failed as no activity. Only their notification, their going
    /// offline or a new stream clears one. Anything heard since the lookup
    /// began is newer and stands, and a call read for someone offline is
    /// one their device left behind, so it is not kept.
    func activityLookedUp(_ activity: UserActivity?, of jid: BareJID, since stamp: Int) {
        guard let activity, activityStamp(of: jid) == stamp else { return }
        guard !activity.showsACall || availability(of: jid).isOnline else { return }
        activityChanged(activity, of: jid)
    }

    /// What they are doing now, nil when they stopped saying: from their
    /// notification, a lookup or their going offline.
    func activityChanged(_ activity: UserActivity?, of jid: BareJID) {
        activityClock += 1
        activityChangedAt[jid] = activityClock
        if activities[jid] != activity {
            activities[jid] = activity
        }
    }

    public func markLeft(_ room: BareJID) {
        roomJoinWaiters.removeValue(forKey: room)?.cancel()
        joinedRooms.remove(room)
        rosters[room]?.removeAll()
        selfNicks[room] = nil
    }

    public func clear() {
        roomJoinWaiters.values.forEach { $0.cancel() }
        roomJoinWaiters.removeAll()
        contacts.removeAll()
        rosters.values.forEach { $0.removeAll() }
        joinedRooms.removeAll()
        selfNicks.removeAll()
        resources.removeAll()
        activities.removeAll()
        activityClock += 1
        activitiesClearedAt = activityClock
        activityChangedAt.removeAll()
    }

    /// What a room answered to our join.
    enum RoomJoinAnswer: Equatable, Sendable {
        case joined
        case refused(condition: String?)
    }

    /// The room's answer to the join on its way, waited for from now on:
    /// ask for it before sending the join, or a quick refusal is missed.
    func nextJoinAnswer(of room: BareJID) -> GroupCallWaiter<RoomJoinAnswer> {
        let waiter = roomJoinWaiters[room] ?? GroupCallWaiter()
        roomJoinWaiters[room] = waiter
        return waiter
    }

    /// Nil without an answer: in ten seconds, or before the stream ended.
    func wait(for waiter: GroupCallWaiter<RoomJoinAnswer>, of room: BareJID) async -> RoomJoinAnswer? {
        let answer = await waiter.wait(timeout: .seconds(10))
        if roomJoinWaiters[room] === waiter { roomJoinWaiters[room] = nil }
        return answer
    }

    func waitForRoomJoin(_ room: BareJID) async -> Bool {
        if joinedRooms.contains(room) { return true }
        return await wait(for: nextJoinAnswer(of: room), of: room) == .joined && !Task.isCancelled
    }

    private func roster(of room: BareJID) -> Roster {
        if let roster = rosters[room] { return roster }
        let roster = Roster()
        rosters[room] = roster
        return roster
    }

    private func applyOccupant(_ presence: WirePresence, room: BareJID) -> Update {
        if case let .error(condition) = presence.kind {
            guard !joinedRooms.contains(room) else { return .updateRejected }
            roomJoinWaiters.removeValue(forKey: room)?.resolve(.refused(condition: condition))
            markLeft(room)
            return .joinFailed(room: room, condition: condition)
        }
        guard let nick = presence.from.resource else { return .ignored }
        let isSelf = presence.occupant?.isSelf == true
        switch presence.kind {
        case .available:
            let occupant = Occupant(
                nick: nick,
                availability: presence.availability,
                status: presence.status,
                affiliation: presence.occupant?.affiliation ?? .none,
                role: presence.occupant?.role ?? .participant,
                realJID: presence.occupant?.realJID?.bare,
                hats: presence.hats,
                displayName: presence.displayName
            )
            roster(of: room)[nick] = occupant
            if isSelf, selfNicks[room] != nick {
                selfNicks[room] = nick
            }
            if isSelf, !joinedRooms.contains(room) {
                joinedRooms.insert(room)
                roomJoinWaiters.removeValue(forKey: room)?.resolve(.joined)
                return .joined(room: room)
            }
            return .occupant(room: room)
        case .unavailable:
            rosters[room]?[nick] = nil
            // A destruction is sent only to the occupant it removes, so it
            // is our own departure even without status 110. Only a room we
            // know or are in can say it is gone.
            if presence.occupant?.roomDestroyed == true, roomJIDs(room) || joinedRooms.contains(room) {
                markLeft(room)
                return .destroyed(room: room)
            }
            if isSelf {
                markLeft(room)
                return .left(room: room)
            }
            return .occupant(room: room)
        case .error, .other:
            return .ignored
        }
    }

    private func applyContact(_ presence: WirePresence, bare: BareJID) -> Update {
        let resource = presence.from.resource ?? ""
        switch presence.kind {
        case .available:
            resources[bare, default: [:]][resource] = ContactPresence(
                availability: presence.availability,
                status: presence.status,
                idleSince: presence.idleSince
            )
        case .unavailable:
            resources[bare]?[resource] = nil
        case .error, .other:
            return .ignored
        }
        // The most available resource represents the contact.
        let best = resources[bare]?.values.min {
            $0.availability.mostAvailableRank < $1.availability.mostAvailableRank
        }
        if contacts[bare] != best {
            contacts[bare] = best
        }
        // Offline, nobody is in a call; one their node still holds was
        // left behind and must not show when they return (ADR-010). Also
        // marks a lookup under way as older than this.
        if best == nil {
            activityChanged(activities[bare].flatMap { $0.showsACall ? nil : $0 }, of: bare)
        }
        return .contact
    }
}
