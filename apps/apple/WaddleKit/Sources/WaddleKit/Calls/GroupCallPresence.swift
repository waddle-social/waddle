import Foundation
import Observation

struct GroupCallParticipantKey: Hashable {
    let nick: String
    let realJID: JID?
}

struct GroupCallPreparationKey: Hashable {
    let room: BareJID
    let participant: GroupCallParticipantKey
}

/// A preparing echo is registered before its presence can reach the room.
@MainActor public final class GroupCallPreparingWaiter {
    let key: GroupCallPreparationKey
    let result = GroupCallWaiter<Bool>()

    init(key: GroupCallPreparationKey) { self.key = key }
}

/// Room-call membership follows active Muji contents, never room membership alone.
@MainActor @Observable public final class GroupCallPresence {
    private struct Announcement {
        struct Start {
            let originID: String
            let date: Date
        }

        private enum Unresolved {
            case one(watermark: Start?, candidate: Start?)
            // Without call IDs on presence, more delayed announcements cannot
            // distinguish two closed periods from the live period.
            case multiple
        }

        enum Activity {
            case awaiting(initiator: BareJID, followsEndAt: Date?, candidate: Start? = nil)
            case bound(Start)
            case reconnecting(Start, localSID: String)
        }

        var activity: Activity?
        private var latest: Start?
        // Keep every identity in the latest second so a replay that is not
        // the last start observed cannot masquerade as a tied successor.
        private var latestIDs: Set<String> = []
        private var endedThrough: (date: Date, anchorIDs: Set<String>)?
        private var unresolved: Unresolved?

        init() {}

        var activeStart: Start? {
            guard case .bound(let start) = activity else { return nil }
            return start
        }

        mutating func expectActivity(from initiator: BareJID) {
            guard activity == nil else { return }
            let followsEndAt = endedThrough.flatMap { end -> Date? in
                if let latest, latest.date >= end.date, !end.anchorIDs.contains(latest.originID) { return nil }
                return end.date
            }
            activity = .awaiting(initiator: initiator, followsEndAt: followsEndAt)
        }

        mutating func endActivity() {
            if case .awaiting(_, _, let candidate) = activity {
                unresolved = unresolved == nil ? .one(watermark: latest, candidate: candidate) : .multiple
            }
            activity = nil
        }

        mutating func resetOccupancy() {
            activity = nil
            unresolved = nil
        }

        mutating func observeStart(_ start: Start, initiator: BareJID?) {
            guard !latestIDs.contains(start.originID), latest.map({ start.date >= $0.date }) ?? true,
                  endedThrough.map({ start.date >= $0.date && !$0.anchorIDs.contains(start.originID) }) ?? true else { return }
            let isLater = start.date != latest?.date
            if isLater { latestIDs.removeAll(keepingCapacity: true) }
            latestIDs.insert(start.originID)
            latest = start
            switch activity {
            case .awaiting(let expected, let followsEndAt, _) where unresolved != nil:
                guard case .one(let watermark, let predecessor) = unresolved else { return }
                if predecessor == nil {
                    unresolved = .one(watermark: watermark, candidate: start)
                } else if expected == initiator, isLater {
                    activity = .awaiting(initiator: expected, followsEndAt: followsEndAt, candidate: start)
                }
            // A tied start needs an end already observed at the new period's
            // first presence. Replayed identities were rejected above.
            case .awaiting(let expected, let followsEndAt, _)
                where expected == initiator && (endedThrough?.date == start.date ? followsEndAt == start.date : isLater):
                activity = .bound(start)
            case .awaiting, .bound, .reconnecting:
                // A conflicting or superseding start makes the observed
                // roster ambiguous until the next activity period.
                activity = nil
            case nil:
                break
            }
        }

        mutating func observeEnd(_ end: CallThreadEnded, live: Bool, hasParticipants: Bool) {
            switch activity {
            case .bound(let start) where start.originID == end.anchorID,
                 .reconnecting(let start, _) where start.originID == end.anchorID:
                activity = nil
            case .awaiting(let initiator, let followsEndAt, let candidate) where candidate?.originID == end.anchorID:
                activity = .awaiting(initiator: initiator, followsEndAt: followsEndAt)
            default: break
            }
            if let ended = end.ended {
                if ended == endedThrough?.date {
                    endedThrough?.anchorIDs.insert(end.anchorID)
                } else if endedThrough.map({ ended > $0.date }) ?? true {
                    endedThrough = (ended, [end.anchorID])
                }
            }
            guard case .one(let watermark, let predecessor) = unresolved else { return }
            let closesUnidentifiedPeriod = predecessor == nil && live && !hasParticipants
                && end.anchorID != watermark?.originID && end.ended.map { ended in
                    watermark.map { ended > $0.date } ?? true
                } == true
            guard predecessor?.originID == end.anchorID || closesUnidentifiedPeriod else { return }
            unresolved = nil
            if case .awaiting(_, _, let candidate?) = activity,
               let endedThrough, candidate.date > endedThrough.date {
                activity = .bound(candidate)
            }
        }
    }

    /// One entry per nick, in first-advertised order; the last identity owns the nick.
    public private(set) var participants: [BareJID: [GroupCallParticipant]] = [:]
    /// Active contents imply audio, even when every participant joins muted.
    public private(set) var media: [BareJID: CallMedia] = [:]
    private var announcements: [BareJID: Announcement] = [:]
    @ObservationIgnored private var active: [BareJID: [GroupCallParticipant]] = [:]
    @ObservationIgnored private var preparing: [BareJID: Set<GroupCallParticipantKey>] = [:]
    @ObservationIgnored private var echoes: [GroupCallPreparationKey: GroupCallPreparingWaiter] = [:]
    @ObservationIgnored private var peers: [GroupCallPreparationKey: GroupCallWaiter<Bool>] = [:]
    /// Who was already preparing when the room echoed a participant's own
    /// preparation. XEP-0272 §Joining has a joiner wait for those, not for
    /// whoever starts preparing afterwards: they in turn wait for the joiner.
    @ObservationIgnored private var awaited: [GroupCallPreparationKey: Set<GroupCallParticipantKey>] = [:]

    public init() {}

    /// Preparation waiters fire after preparation changes, before the active view changes.
    /// With `ignoringCallMarker` the sender is taken to be out of the call
    /// whatever its presence says.
    public func apply(_ presence: WirePresence, ignoringCallMarker: Bool = false) {
        guard let nick = presence.from.resource else { return }
        // An error from an occupant's address means they are not in the
        // room; subscription traffic says nothing about a call.
        switch presence.kind {
        case .available, .unavailable, .error: break
        case .other: return
        }
        let room = presence.from.bare
        let identity = GroupCallParticipantKey(nick: nick, realJID: presence.occupant?.realJID)
        let marker = presence.kind == .available && !ignoringCallMarker ? presence.groupCall : nil
        if marker?.isPreparing == true {
            let key = GroupCallPreparationKey(room: room, participant: identity)
            if let waiter = echoes.removeValue(forKey: key) {
                awaited[key] = preparing[room, default: []].subtracting([identity])
                waiter.result.resolve(true)
            }
            preparing[room, default: []].insert(identity)
        } else {
            preparing[room] = preparing[room]?.filter { !matches($0, identity, includeAggregate: identity.realJID == nil) }
            if preparing[room]?.isEmpty == true { preparing[room] = nil }
            // Whoever finished is no longer waited for, even if they prepare again.
            let stillPreparing = preparing[room] ?? []
            for key in awaited.keys where key.room == room { awaited[key]?.formIntersection(stillPreparing) }
        }
        for key in peers.keys.filter({ $0.room == room && !hasOtherPreparing($0) }) {
            peers.removeValue(forKey: key)?.resolve(true)
        }
        if let marker, let tracks = marker.media {
            let participant = GroupCallParticipant(nick: nick, realJID: identity.realJID, media: tracks,
                isHandRaised: marker.isHandRaised, isMuted: marker.isMuted)
            if let index = active[room]?.firstIndex(where: { $0.nick == nick && $0.realJID == identity.realJID }) {
                active[room]?[index] = participant
            } else {
                active[room, default: []].append(participant)
            }
            publish(room)
        } else if marker?.isPreparing != true {
            removeActive(in: room, identity: identity, includeAggregate: identity.realJID == nil)
        }
    }

    /// Someone in `room` is advertising a call.
    public func hasCall(in room: BareJID) -> Bool {
        participants[room]?.isEmpty == false
    }

    /// A joined room went from empty to active. The room follows the
    /// reflected presence with its announcement when this is a new call.
    func expectAnnouncement(in room: BareJID, from initiator: BareJID) {
        announcements[room, default: Announcement()].expectActivity(from: initiator)
    }

    /// Muji presence carries no call ID. Only an undelayed, room-authored
    /// start can establish a binding. Exact ends can also come from MAM.
    func observeAnnouncement(_ message: WireMessage, in conversation: ConversationID) {
        let room = conversation.jid
        guard message.isRoomSystemMessage(in: conversation), var announcement = announcements[room] else { return }
        if let end = message.callThreadEnded {
            announcement.observeEnd(end, live: message.isLive && message.timestamp == nil, hasParticipants: hasCall(in: room))
            announcements[room] = announcement
            return
        }
        guard message.isLive, message.timestamp == nil, let anchor = message.roomCallAnchor(in: conversation),
              let originID = message.identity.originID, !originID.isEmpty, let started = anchor.started else { return }
        announcement.observeStart(.init(originID: originID, date: started), initiator: anchor.initiator)
        announcements[room] = announcement
    }

    func matchesCurrentAnnouncement(_ item: TimelineItem, reconnectingLocalSID: String? = nil) -> Bool {
        guard item.callAnchor != nil, let originID = item.identity.originID else { return false }
        switch announcements[item.conversation.jid]?.activity {
        case .bound(let start):
            return start.originID == originID
        case .reconnecting(let start, let localSID):
            return start.originID == originID && localSID == reconnectingLocalSID
        default:
            return false
        }
    }

    func predatesCurrentAnnouncement(_ item: TimelineItem) -> Bool {
        guard let current = announcements[item.conversation.jid]?.activeStart,
              let started = item.callAnchor?.started else { return false }
        return started < current.date
    }

    func confirmContinuity(in room: BareJID, localSID: String) {
        guard case .reconnecting(let start, let sid) = announcements[room]?.activity, sid == localSID else { return }
        announcements[room]?.activity = .bound(start)
    }

    func discardContinuity(in room: BareJID, localSID: String) {
        guard case .reconnecting(_, let sid) = announcements[room]?.activity, sid == localSID else { return }
        announcements[room]?.activity = nil
    }

    /// A local leave drops its exact resource and an identity-less aggregate entry.
    public func clearParticipant(in room: BareJID, nick: String, realJID: JID? = nil) {
        removeActive(in: room, identity: .init(nick: nick, realJID: realJID), includeAggregate: true)
    }

    /// Only one echo waiter per participant exists; replacement cancels the previous one.
    public func registerPreparingEcho(in room: BareJID, nick: String, realJID: JID?) -> GroupCallPreparingWaiter {
        let key = GroupCallPreparationKey(room: room, participant: .init(nick: nick, realJID: realJID))
        let waiter = GroupCallPreparingWaiter(key: key)
        echoes.updateValue(waiter, forKey: key)?.result.cancel()
        awaited[key] = nil
        return waiter
    }

    public func awaitPreparingEcho(_ waiter: GroupCallPreparingWaiter, timeout: Duration) async -> Bool {
        let completed = await waiter.result.wait(timeout: timeout) == true
        if echoes[waiter.key] === waiter { echoes[waiter.key] = nil }
        return completed
    }

    /// Waits for the participants who were preparing when the room echoed
    /// ours. Same-nick sibling resources count as other participants.
    public func awaitNoOtherPreparing(in room: BareJID, nick: String, realJID: JID?, timeout: Duration) async -> Bool {
        let key = GroupCallPreparationKey(room: room, participant: .init(nick: nick, realJID: realJID))
        guard hasOtherPreparing(key) else {
            awaited[key] = nil
            return !Task.isCancelled
        }
        let waiter = GroupCallWaiter<Bool>()
        peers.updateValue(waiter, forKey: key)?.cancel()
        let completed = await waiter.wait(timeout: timeout) == true
        if peers[key] === waiter {
            peers[key] = nil
            awaited[key] = nil
        }
        return completed
    }

    public func cancelPreparationWaiters(in room: BareJID, nick: String) {
        for key in echoes.keys.filter({ $0.room == room && $0.participant.nick == nick }) {
            echoes.removeValue(forKey: key)?.result.cancel()
        }
        for key in peers.keys.filter({ $0.room == room && $0.participant.nick == nick }) {
            peers.removeValue(forKey: key)?.cancel()
        }
        for key in awaited.keys where key.room == room && key.participant.nick == nick { awaited[key] = nil }
    }

    /// This client is no longer in `room`: it hears nothing more about the
    /// room's call, and a rejoin replays only who is there then. Forgetting
    /// the room keeps a stale preparing entry from stalling every later join.
    public func clearRoom(_ room: BareJID) {
        for key in echoes.keys.filter({ $0.room == room }) { echoes.removeValue(forKey: key)?.result.cancel() }
        for key in peers.keys.filter({ $0.room == room }) { peers.removeValue(forKey: key)?.cancel() }
        for key in awaited.keys where key.room == room { awaited[key] = nil }
        preparing[room] = nil
        active[room] = nil
        // Keep the replay watermark. Expectations and uncertainty belong to
        // the occupancy that observed the participant's active presence.
        announcements[room]?.resetOccupancy()
        publish(room)
    }

    /// Stream loss forgets room advertisements and completes every pending waiter.
    public func clear() {
        resetMembership()
        announcements.removeAll()
    }

    /// A verified local mixer session can bridge a stream gap. Only its
    /// own active echo promotes the binding back to the room's lifetime.
    func streamLost(retaining localCall: (room: BareJID, sid: String)?) {
        resetMembership()
        for room in announcements.keys {
            let activity = announcements[room]?.activity
            announcements[room]?.resetOccupancy()
            guard let localCall, localCall.room == room else { continue }
            switch activity {
            case .bound(let start):
                announcements[room]?.activity = .reconnecting(start, localSID: localCall.sid)
            case .reconnecting(_, let sid) where sid == localCall.sid:
                announcements[room]?.activity = activity
            default: break
            }
        }
    }

    private func resetMembership() {
        for waiter in echoes.values { waiter.result.cancel() }
        for waiter in peers.values { waiter.cancel() }
        echoes.removeAll()
        peers.removeAll()
        awaited.removeAll()
        preparing.removeAll()
        active.removeAll()
        participants.removeAll()
        media.removeAll()
    }

    private func hasOtherPreparing(_ key: GroupCallPreparationKey) -> Bool {
        let current = preparing[key.room, default: []]
        if let earlier = awaited[key] { return !earlier.isDisjoint(with: current) }
        // No echo was seen for this participant: everyone else preparing counts.
        return current.contains { $0 != key.participant }
    }

    private func matches(_ key: GroupCallParticipantKey, _ target: GroupCallParticipantKey, includeAggregate: Bool) -> Bool {
        key.nick == target.nick && (target.realJID == nil || key.realJID == target.realJID || (includeAggregate && key.realJID == nil))
    }

    private func removeActive(in room: BareJID, identity: GroupCallParticipantKey, includeAggregate: Bool) {
        active[room]?.removeAll { matches(.init(nick: $0.nick, realJID: $0.realJID), identity, includeAggregate: includeAggregate) }
        publish(room)
    }

    private func publish(_ room: BareJID) {
        guard let entries = active[room], !entries.isEmpty else {
            active[room] = nil
            if participants.removeValue(forKey: room) != nil {
                announcements[room]?.endActivity()
            }
            if media[room] != nil { media[room] = nil }
            return
        }
        var projected: [GroupCallParticipant] = []
        for entry in entries {
            if let index = projected.firstIndex(where: { $0.nick == entry.nick }) {
                let previous = projected[index]
                // One row per nick: each device keeps its own flags, and the
                // row has a hand up if any does and is muted only if all are.
                projected[index] = GroupCallParticipant(nick: entry.nick, realJID: entry.realJID,
                    media: CallMedia(audio: previous.media.audio || entry.media.audio, video: previous.media.video || entry.media.video),
                    isHandRaised: previous.isHandRaised || entry.isHandRaised, isMuted: previous.isMuted && entry.isMuted)
            } else {
                projected.append(entry)
            }
        }
        if participants[room] != projected { participants[room] = projected }
        let aggregate = CallMedia(audio: true, video: entries.contains { $0.media.video })
        if media[room] != aggregate { media[room] = aggregate }
    }
}
