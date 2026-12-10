import Foundation

extension SessionCoordinator {
    /// Reloads the community's events and whether this account is a
    /// community owner. A failed fetch keeps what was shown.
    public func refreshEvents(at now: Date = Date()) async {
        let refresh = events.begin()
        guard !isStopped, connection == .online else {
            events.cancel(refresh)
            return
        }
        let port = self.port
        async let fetched = Self.attempt { try await port.fetchEvents() }
        async let isOwner = port.isCommunityOwner()
        let (list, owner) = await (fetched, isOwner)
        guard events.isCurrent(refresh) else { return }
        if let list { events.publish(events: list, refresh: refresh) }
        // The same question the admin console's entry asks once connected.
        if owner { isCommunityOwner = true }
        events.finish(failed: list == nil, isOwner: owner, at: now)
    }

    /// Learns whether this account owns or administers `event`'s room, so
    /// may cancel the event (#3612). A room is asked once per connection;
    /// when its lists cannot be read it is asked again next time.
    public func learnEventRoomStanding(for event: CommunityEvent) async {
        let epoch = connectionEpoch
        guard !events.canChange(event), let room = event.workspaceRoom,
              connection == .online, events.shouldAsk(about: room, onConnection: epoch) else { return }
        let members = try? await port.listMembers(of: room)
        // An answer from a stopped or replaced connection belongs to no session.
        guard !isStopped, epoch == connectionEpoch else { return }
        guard let members else {
            events.forgetAsked(room)
            return
        }
        let administers = members.contains {
            $0.jid == account.jid && ($0.affiliation == .owner || $0.affiliation == .admin)
        }
        if administers { events.noteAdministered(room) }
    }

    /// Creates or edits an event and shows it as the server stored it.
    /// Throws `PortError`.
    @discardableResult
    public func saveEvent(_ draft: EventDraft) async throws -> CommunityEvent {
        let event = try await whileOnline { try await port.publishEvent(draft) }
        events.save(event)
        return event
    }

    /// Cancels an event, every date of it. Throws `PortError`.
    public func cancelEvent(_ eventID: String) async throws {
        try await whileOnline { try await port.cancelEvent(eventID) }
        events.remove(eventID)
    }

    /// Cancels one date of a series and keeps the rest. Throws `PortError`;
    /// `invalidRequest` for an event that does not repeat.
    public func cancelOccurrence(_ occurrence: EventOccurrence) async throws {
        guard let recurrenceStart = occurrence.recurrenceStart else { throw PortError.invalidRequest }
        let event = try await whileOnline {
            try await port.cancelOccurrence(recurrenceStart, of: occurrence.eventID)
        }
        events.save(event)
    }

    /// Sets the user's reply to an event. Shown at once and undone if the
    /// server refuses; replies to one event are sent one after another, so
    /// quick taps end as the last one left them. Choosing the reply already
    /// shown asks nothing. Throws `PortError`.
    public func reply(_ reply: EventReply, to eventID: String) async throws {
        guard !isStopped, connection == .online else { throw PortError.notConnected }
        guard let event = events.event(eventID) else { throw PortError.invalidRequest }
        guard events.myReply(to: eventID) != reply else { return }
        let edit = events.edit(reply, of: eventID)
        let port = self.port
        let uid = event.uid
        let write = events.afterEarlierReplyWrites(of: eventID) {
            try await port.reply(reply, toEvent: uid)
        }
        do {
            try await write.value
            events.sent(reply, of: eventID)
        } catch {
            events.undo(edit, of: eventID)
            throw error
        }
    }

    /// Every date of the matching events in `range` as seen in `timeZone`,
    /// earliest first, all-day ones first on their day.
    public func eventOccurrences(
        in range: Range<Date>, timeZone: TimeZone, filter: EventFilter = .all
    ) -> [EventOccurrence] {
        eventOccurrences(for: filter.apply(to: events.events, for: account.jid), in: range, timeZone: timeZone)
    }

    func eventOccurrences(for events: [CommunityEvent], in range: Range<Date>, timeZone: TimeZone) -> [EventOccurrence] {
        events.filter { $0.start != nil }
            .flatMap { port.occurrences(of: $0, in: range) }
            .filter { $0.overlaps(range, in: timeZone) }
            .map { (occurrence: $0, start: $0.start.date(in: timeZone)) }
            .sorted { first, second in
                if first.start != second.start { return first.start < second.start }
                if first.occurrence.isAllDay != second.occurrence.isAllDay { return first.occurrence.isAllDay }
                return (first.occurrence.title, first.occurrence.id) < (second.occurrence.title, second.occurrence.id)
            }
            .map(\.occurrence)
    }
}
