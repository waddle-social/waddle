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
    private struct Announcements {
        private enum Binding {
            case awaiting(BareJID)
            case bound(String)
        }

        struct LocalStart {
            var pendingSID: String?
            let initiator: BareJID
            var awaitsEcho = true
            var observedParticipant = false
        }

        private var binding: Binding?
        private var seenStarts: Set<String> = []
        private var seenEnds: Set<String> = []
        private var unmatchedStarts: [String: BareJID] = [:]
        // Includes the open period until it has a bound announcement.
        private var unannouncedPeriods: [BareJID?: Int] = [:]
        private var lastBoundStart: Date?
        // A send can race a peer's start. The room names the actual initiator.
        var localStart: LocalStart?
        private var closedLocalStart: LocalStart?
        var awaitsLocalEcho: Bool { localStart?.awaitsEcho == true }
        private var canBindNewPeriod: Bool { unannouncedPeriods.isEmpty && closedLocalStart == nil }

        var activeID: String? {
            guard case .bound(let id) = binding else { return nil }
            return id
        }

        mutating func beginPeriod(initiator: BareJID?) {
            guard localStart?.observedParticipant != true else { return }
            localStart?.observedParticipant = true
            guard activeID == nil else { return }
            if canBindNewPeriod, let initiator { binding = .awaiting(initiator) }
            unannouncedPeriods[initiator, default: 0] += 1
        }

        mutating func observeLocalEcho(wasActive: Bool) {
            guard let localStart else { return }
            if !wasActive { beginPeriod(initiator: localStart.initiator) }
            if activeID == nil {
                self.localStart?.awaitsEcho = false
            } else {
                self.localStart = nil
            }
        }

        mutating func finishLocalStart() {
            if let localStart, !localStart.observedParticipant, activeID == nil {
                if localStart.pendingSID == nil {
                    unannouncedPeriods[localStart.initiator, default: 0] += 1
                } else {
                    // Leaving can race the enqueue. Keep this uncertainty
                    // until the send reports whether it reached the driver.
                    closedLocalStart = localStart
                }
            }
            localStart = nil
        }

        mutating func settleLocalSend(sid: String, sent: Bool, hasParticipants: Bool) {
            if localStart?.pendingSID == sid {
                if sent {
                    localStart?.pendingSID = nil
                } else {
                    localStart = nil
                }
            }
            guard let closedLocalStart, closedLocalStart.pendingSID == sid else { return }
            self.closedLocalStart = nil
            if sent { unannouncedPeriods[closedLocalStart.initiator, default: 0] += 1 }
            if !hasParticipants, !awaitsLocalEcho { accountForClosedPeriods() }
        }

        mutating func endPeriod() {
            finishLocalStart()
            binding = nil
            accountForClosedPeriods()
        }

        mutating func resetStream() {
            binding = nil
            localStart = nil
            closedLocalStart = nil
            unannouncedPeriods.removeAll()
            unmatchedStarts.removeAll()
        }

        mutating func observeStart(_ id: String, initiator: BareJID, started: Date, hasParticipants: Bool) {
            // A server timestamp can exclude an older start. A same-second
            // or later timestamp still needs the live observation.
            guard seenStarts.insert(id).inserted,
                  lastBoundStart.map({ started >= $0 }) ?? true else { return }
            if !seenEnds.contains(id) {
                let matchesLocal = localStart?.initiator == initiator
                let matchesPeriod = switch binding {
                case .awaiting(let expected): (hasParticipants && expected == initiator) || matchesLocal
                case nil: matchesLocal && canBindNewPeriod
                case .bound: false
                }
                if matchesPeriod {
                    if case .awaiting(let expected) = binding { accountForPeriod(from: expected) }
                    binding = .bound(id)
                    lastBoundStart = started
                    if !matchesLocal || !awaitsLocalEcho { localStart = nil }
                    return
                }
                // Competing starts leave this period ambiguous until it closes.
                finishLocalStart()
                binding = nil
            }
            if hasUnannouncedStart(from: initiator) { unmatchedStarts[id] = initiator }
            if !hasParticipants, !awaitsLocalEcho { accountForClosedPeriods() }
        }

        mutating func observeEnd(_ id: String, hasParticipants: Bool) {
            seenEnds.insert(id)
            if activeID == id {
                binding = nil
                localStart = nil
            }
            if !hasParticipants, !awaitsLocalEcho { accountForClosedPeriods() }
        }

        private mutating func accountForClosedPeriods() {
            // An end alone says nothing about an unheard start. Account
            // for exact pairs once, while empty, against observed starts
            // by the same initiator. Only a later period can bind.
            for (id, initiator) in unmatchedStarts where seenEnds.contains(id) && unannouncedPeriods[initiator] != nil {
                unmatchedStarts[id] = nil
                accountForPeriod(from: initiator)
            }
            unmatchedStarts = unmatchedStarts.filter { hasUnannouncedStart(from: $0.value) }
        }

        private func hasUnannouncedStart(from initiator: BareJID) -> Bool {
            unannouncedPeriods[initiator] != nil || closedLocalStart?.initiator == initiator
        }

        private mutating func accountForPeriod(from initiator: BareJID) {
            guard let count = unannouncedPeriods[initiator] else { return }
            unannouncedPeriods[initiator] = count == 1 ? nil : count - 1
        }
    }

    /// One entry per nick, in first-advertised order; the last identity owns the nick.
    public private(set) var participants: [BareJID: [GroupCallParticipant]] = [:]
    /// Active contents imply audio, even when every participant joins muted.
    public private(set) var media: [BareJID: CallMedia] = [:]
    private var announcements: [BareJID: Announcements] = [:]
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

    /// Only the initial active send from this device can open a local period.
    func observeLocalActivityStart(in room: BareJID, from initiator: BareJID, sid: String) {
        guard !hasCall(in: room) else { return }
        announcements[room, default: Announcements()].localStart = .init(pendingSID: sid, initiator: initiator)
    }

    func settleLocalActivityStart(in room: BareJID, sid: String, sent: Bool) {
        announcements[room]?.settleLocalSend(sid: sid, sent: sent, hasParticipants: hasCall(in: room))
    }

    func observeLocalActivityEcho(in room: BareJID, wasActive: Bool) {
        announcements[room]?.observeLocalEcho(wasActive: wasActive)
    }

    /// A joined room went from empty to active with a new peer advertisement.
    func observeActivityStart(in room: BareJID, from initiator: BareJID?) {
        announcements[room, default: Announcements()].beginPeriod(initiator: initiator)
    }

    /// Muji presence carries no call ID. Only a fresh room-authored start
    /// seen within an uninterrupted, unambiguous period can identify it.
    func observeAnnouncement(_ message: WireMessage, in conversation: ConversationID) {
        let room = conversation.jid
        guard message.isRoomSystemMessage(in: conversation) else { return }
        if let end = message.callThreadEnded {
            announcements[room, default: Announcements()].observeEnd(end.anchorID, hasParticipants: hasCall(in: room))
        } else if message.isLive, message.timestamp == nil, let anchor = message.roomCallAnchor(in: conversation),
                  let id = message.identity.originID, !id.isEmpty, let initiator = anchor.initiator, let started = anchor.started {
            announcements[room, default: Announcements()].observeStart(
                id, initiator: initiator, started: started, hasParticipants: hasCall(in: room)
            )
        }
    }

    func matchesCurrentAnnouncement(_ item: TimelineItem) -> Bool {
        guard item.callAnchor != nil, let id = item.identity.originID else { return false }
        return announcements[item.conversation.jid]?.activeID == id
    }

    /// A local leave drops its exact resource and an identity-less aggregate entry.
    public func clearParticipant(in room: BareJID, nick: String, realJID: JID? = nil) {
        if announcements[room]?.localStart != nil {
            if hasCall(in: room) {
                announcements[room]?.finishLocalStart()
            } else {
                announcements[room]?.endPeriod()
            }
        }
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
        // A later occupancy can hear announcements for periods we already saw.
        announcements[room]?.endPeriod()
        publish(room)
    }

    /// Stream loss forgets room advertisements and completes every pending waiter.
    public func clear() {
        resetMembership()
        announcements.removeAll()
    }

    /// The local mixer may stay connected. A new stream cannot attest to
    /// what happened to the room's advertisements during the gap.
    /// The first person is in a room's call (true), or the last one left.
    @ObservationIgnored var onCallChanged: (@MainActor (BareJID, Bool) -> Void)?

    func streamLost() {
        resetMembership()
        for room in announcements.keys { announcements[room]?.resetStream() }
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
            let hadPeople = participants.removeValue(forKey: room) != nil
            if hadPeople, announcements[room]?.awaitsLocalEcho != true {
                announcements[room]?.endPeriod()
            }
            if media[room] != nil { media[room] = nil }
            if hadPeople { onCallChanged?(room, false) }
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
        let isNew = participants[room] == nil
        if participants[room] != projected { participants[room] = projected }
        let aggregate = CallMedia(audio: true, video: entries.contains { $0.media.video })
        if media[room] != aggregate { media[room] = aggregate }
        if isNew { onCallChanged?(room, true) }
    }
}
