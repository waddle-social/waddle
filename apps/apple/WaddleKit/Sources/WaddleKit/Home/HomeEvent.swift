import Foundation

public enum HomeEvent: Equatable {
    case scheduled(title: String, when: String)
    case loading
    case failed
    case empty

    @MainActor
    static func next(in session: SessionCoordinator, at now: Date, timeZone: TimeZone, locale: Locale) -> Self {
        let calendar = CalendarDay.gregorian(timeZone)
        let events = session.events.events
        // Web Home's calendar puts all-day occurrences first, even across days.
        let allDay = events.filter { event in
            event.start?.isAllDay == true || event.changed.contains { $0.start?.isAllDay == true }
        }
        let occurrence = nextOccurrence(for: allDay, in: session, since: now, timeZone: timeZone, matching: \.isAllDay)
            ?? nextOccurrence(for: events, in: session, since: now, timeZone: timeZone, matching: { _ in true })
        guard let occurrence else {
            if session.events.failed { return .failed }
            if session.events.isLoading { return .loading }
            return .empty
        }

        let style = Date.FormatStyle(locale: locale, calendar: calendar, timeZone: timeZone)
            .weekday(.abbreviated).month(.abbreviated).day()
        let start = occurrence.start.date(in: timeZone)
        let when = start.formatted(occurrence.isAllDay ? style : style.hour().minute())
        return .scheduled(title: occurrence.title, when: when)
    }

    @MainActor
    private static func nextOccurrence(
        for events: [CommunityEvent],
        in session: SessionCoordinator,
        since now: Date,
        timeZone: TimeZone,
        matching includes: (CalendarMoment) -> Bool
    ) -> EventOccurrence? {
        guard !events.isEmpty else { return nil }
        let week = EventsWeek(now: now, timeZone: timeZone)
        let calendar = CalendarDay.gregorian(timeZone)
        let horizon = calendar.date(byAdding: .year, value: 1, to: now) ?? week.range.upperBound

        func first(in range: Range<Date>) -> EventOccurrence? {
            session.eventOccurrences(for: events, in: range, timeZone: timeZone).first {
                includes($0.start) && $0.overlaps(now..<range.upperBound, in: timeZone, endingAt: $0.displayEnd)
            }
        }

        if let next = first(in: week.range) ?? first(in: week.range.upperBound..<horizon) {
            return next
        }

        // One-offs can be scheduled beyond the recurrence horizon.
        let distant = events.lazy.filter { $0.recurrence == nil }.compactMap(\.start).filter(includes)
            .map { $0.date(in: timeZone) }.filter { $0 >= horizon }.min()
        guard let distant else { return nil }
        let dayEnd = CalendarDay(distant, in: timeZone).advanced(by: 1).start(in: timeZone)
        return session.eventOccurrences(for: events, in: distant..<dayEnd, timeZone: timeZone).first {
            includes($0.start) && $0.start.date(in: timeZone) >= distant
        }
    }
}
