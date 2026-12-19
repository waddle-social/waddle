import Foundation

/// What a meeting link leads to at one moment.
public enum MeetingState: Equatable, Sendable {
    /// Nothing is known yet: not connected, or the calendar is on its way.
    case loading
    /// The calendar could not be read.
    case unavailable
    /// Not on this account's calendar: cancelled, mistyped, or another
    /// account's. The calendar cannot tell which.
    case notFound
    case noRoom(CommunityEvent)
    /// Too early to join.
    case upcoming(CommunityEvent, EventOccurrence)
    case open(CommunityEvent, EventOccurrence, hasStarted: Bool)
    /// Nil when no date is left or ever was: none set, or every one cancelled.
    case ended(CommunityEvent, EventOccurrence?)
}

extension MeetingState {
    /// How long before its start a meeting can be joined.
    static let opensAhead: TimeInterval = 15 * 60
    /// How far ahead the next date is looked for.
    private static let lookahead: TimeInterval = 5 * 366 * 86_400

    /// Where `event` stands at `now`: the date running, else the next one,
    /// else the last one held. The dates are the shared core's, which
    /// leaves cancelled ones out and gives moved ones where they moved to.
    @MainActor
    init(of event: CommunityEvent, in session: SessionCoordinator, at now: Date, timeZone: TimeZone) {
        guard event.workspaceRoom != nil else {
            self = .noRoom(event)
            return
        }
        func dates(_ range: Range<Date>) -> [EventOccurrence] {
            session.eventOccurrences(for: [event], in: range, timeZone: timeZone)
        }
        // A date with no usable end is found by its start, and may have
        // started up to an hour ago. Most meetings are soon, so the years
        // ahead are walked only for the others.
        let earliest = now - EventOccurrence.missingTimedEndDuration
        let next = [now + 31 * 86_400, now + Self.lookahead].lazy
            .compactMap { dates(earliest..<$0).first { $0.meetingEnd(in: timeZone) > now } }.first
        if let next {
            let start = next.start.date(in: timeZone)
            self = start - Self.opensAhead > now ? .upcoming(event, next) : .open(event, next, hasStarted: start <= now)
            return
        }
        let starts = ([event.start] + event.changed.map(\.start)).compactMap { $0?.date(in: timeZone) }
        let first = starts.min().flatMap { $0 < now ? $0 : nil }
        self = .ended(event, first.flatMap { dates($0..<now).last })
    }

    /// When time alone next changes this; nil when it never does.
    func nextChange(in timeZone: TimeZone) -> Date? {
        switch self {
        case .loading, .unavailable, .notFound, .noRoom, .ended: nil
        case let .upcoming(_, date): date.start.date(in: timeZone) - Self.opensAhead
        case let .open(_, date, hasStarted): hasStarted ? date.meetingEnd(in: timeZone) : date.start.date(in: timeZone)
        }
    }
}

extension EventOccurrence {
    /// When a meeting on this date is over. Without an end, or with one
    /// that is not after its start, it counts as an hour.
    func meetingEnd(in timeZone: TimeZone) -> Date {
        let start = start.date(in: timeZone)
        if let end = end?.date(in: timeZone), end > start { return end }
        if case let .day(day) = self.start { return day.advanced(by: 1).start(in: timeZone) }
        return start + Self.missingTimedEndDuration
    }
}
