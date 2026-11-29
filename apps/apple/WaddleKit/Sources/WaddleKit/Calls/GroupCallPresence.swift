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

        var expectedInitiator: BareJID?
        var latest: Start?
        var isBound = false
        var unresolvedInitiators: Set<BareJID> = []

        var activeOriginID: String? { isBound ? latest?.originID : nil }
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

    /// A joined room just went from empty to active. The server follows
    /// that participant's reflected presence with the room's call anchor.
    func expectAnnouncement(in room: BareJID, from initiator: BareJID) {
        var announcement = announcements[room] ?? Announcement()
        // An undelayed announcement from this initiator could still be in
        // flight from a previous, unverified call heard during this occupancy.
        guard !announcement.unresolvedInitiators.contains(initiator) else { return }
        announcement.expectedInitiator = initiator
        announcements[room] = announcement
    }

    /// Presence carries no call ID. Bind its lifetime to a live,
    /// room-authored announcement, never to an older copy read from history.
    func observeAnnouncement(_ message: WireMessage, in conversation: ConversationID) {
        let room = conversation.jid
        guard message.isLive, message.isRoomSystemMessage(in: conversation),
              var announcement = announcements[room] else { return }
        if let ended = message.callThreadEnded, announcement.activeOriginID == ended.anchorID {
            announcement.isBound = false
            announcement.expectedInitiator = nil
            announcements[room] = announcement
            return
        }
        guard message.timestamp == nil, let anchor = message.roomCallAnchor(in: conversation),
              let initiator = announcement.expectedInitiator,
              let originID = message.identity.originID, !originID.isEmpty,
              let started = anchor.started, announcement.latest.map({ started >= $0.date }) ?? true,
              originID != announcement.latest?.originID
        else { return }
        // A newer start from someone else or two distinct starts in the
        // same server second make the observed presence ambiguous.
        if anchor.initiator != initiator || started == announcement.latest?.date {
            if !announcement.isBound { announcement.unresolvedInitiators.insert(initiator) }
            announcement.expectedInitiator = nil
            announcement.isBound = false
        } else {
            announcement.isBound = true
        }
        announcement.latest = Announcement.Start(originID: originID, date: started)
        announcements[room] = announcement
    }

    func matchesCurrentAnnouncement(_ item: TimelineItem) -> Bool {
        guard item.callAnchor != nil, let originID = item.identity.originID else { return false }
        return currentAnnouncementOriginID(in: item.conversation.jid) == originID
    }

    func currentAnnouncementOriginID(in room: BareJID) -> String? { announcements[room]?.activeOriginID }

    func predatesCurrentAnnouncement(_ item: TimelineItem) -> Bool {
        guard let observed = announcements[item.conversation.jid], observed.isBound,
              let currentStarted = observed.latest?.date, let started = item.callAnchor?.started else { return false }
        return started < currentStarted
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
        announcements[room] = announcements[room]?.latest.map { Announcement(latest: $0) }
        publish(room)
    }

    /// Stream loss forgets room advertisements and completes every pending waiter.
    public func clear() {
        for waiter in echoes.values { waiter.result.cancel() }
        for waiter in peers.values { waiter.cancel() }
        echoes.removeAll()
        peers.removeAll()
        awaited.removeAll()
        preparing.removeAll()
        active.removeAll()
        participants.removeAll()
        media.removeAll()
        announcements.removeAll()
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
            if participants[room] != nil { participants[room] = nil }
            if media[room] != nil { media[room] = nil }
            if var announcement = announcements[room], let initiator = announcement.expectedInitiator {
                if !announcement.isBound { announcement.unresolvedInitiators.insert(initiator) }
                announcement.expectedInitiator = nil
                announcement.isBound = false
                announcements[room] = announcement
            }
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
