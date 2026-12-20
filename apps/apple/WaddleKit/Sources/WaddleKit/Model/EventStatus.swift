import Foundation

/// The time-sensitive label on a timed occurrence.
public enum EventStatus: Equatable, Sendable {
    case startingSoon
    case happeningNow

    public var label: String {
        switch self {
        case .startingSoon: "Starting soon"
        case .happeningNow: "Happening now"
        }
    }
}

extension EventOccurrence {
    static let missingTimedEndDuration: TimeInterval = 60 * 60

    /// The end used for live status, the seven-day list and a meeting's
    /// link. A timed event without an end, or with one that is not after
    /// its start, runs for an hour, as on the web (`eventRunningEndMs`).
    var displayEnd: CalendarMoment? {
        guard case let .instant(start) = start else { return end }
        if case let .instant(finish)? = end, finish > start { return end }
        return .instant(start.addingTimeInterval(Self.missingTimedEndDuration))
    }

    public func status(at now: Date) -> EventStatus? {
        guard case let .instant(start) = start, case let .instant(finish)? = displayEnd else { return nil }
        guard now < finish, start.timeIntervalSince(now) <= 2 * 60 * 60 else { return nil }
        return now < start ? .startingSoon : .happeningNow
    }
}
