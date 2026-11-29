import Foundation

public enum HomeEvent: Equatable {
    case scheduled(title: String, when: String)
    case loading
    case failed
    case empty

    @MainActor
    public static func next(in session: SessionCoordinator, at now: Date, timeZone: TimeZone, locale: Locale) -> Self {
        guard let occurrence = selection(in: session, at: now, timeZone: timeZone) else {
            if session.events.failed { return .failed }
            if session.events.isLoading { return .loading }
            return .empty
        }

        let style = Date.FormatStyle(locale: locale, calendar: CalendarDay.gregorian(timeZone), timeZone: timeZone)
            .weekday(.abbreviated).month(.abbreviated).day()
        let start = occurrence.start.date(in: timeZone)
        let when = start.formatted(occurrence.isAllDay ? style : style.hour().minute())
        return .scheduled(title: occurrence.title, when: when)
    }

    struct Selection {
        let events: [CommunityEvent]
        let timeZone: TimeZone
        let validity: Range<Date>
        let occurrence: EventOccurrence?

        func isCurrent(for events: [CommunityEvent], at now: Date, timeZone: TimeZone) -> Bool {
            validity.contains(now) && self.timeZone == timeZone && self.events == events
                && (occurrence?.isUpcomingOrOngoing(at: now, in: timeZone) ?? true)
        }
    }

    @MainActor
    private static func selection(in session: SessionCoordinator, at now: Date, timeZone: TimeZone) -> EventOccurrence? {
        let events = session.events.events
        if let cached = session.events.homeEventSelection, cached.isCurrent(for: events, at: now, timeZone: timeZone) {
            return cached.occurrence
        }

        let today = CalendarDay(now, in: timeZone)
        let week = today.start(in: timeZone)..<today.advanced(by: 7).start(in: timeZone)
        // Move the recurrence search horizon at the local day boundary, so
        // a cached empty result is valid while that horizon stays in place.
        // A year from tomorrow, so a yearly event that ended earlier today
        // still finds its next date.
        let horizon = CalendarDay.gregorian(timeZone)
            .date(byAdding: .year, value: 1, to: today.advanced(by: 1).start(in: timeZone)) ?? week.upperBound

        // Web Home's calendar puts all-day occurrences first, even across days.
        let allDay = events.filter { event in
            event.start?.isAllDay == true || event.changed.contains { $0.start?.isAllDay == true }
        }
        let occurrence = nextOccurrence(for: allDay, matching: \.isAllDay)
            ?? nextOccurrence(for: events, matching: { !$0.isAllDay })
        session.events.homeEventSelection = Selection(
            events: events, timeZone: timeZone, validity: now..<today.advanced(by: 1).start(in: timeZone),
            occurrence: occurrence
        )
        return occurrence

        func nextOccurrence(for events: [CommunityEvent], matching includes: (CalendarMoment) -> Bool) -> EventOccurrence? {
            guard !events.isEmpty else { return nil }

            func first(in range: Range<Date>) -> EventOccurrence? {
                session.eventOccurrences(for: events, in: range, timeZone: timeZone).first {
                    includes($0.start) && $0.isUpcomingOrOngoing(at: now, in: timeZone)
                }
            }

            if let next = first(in: week) ?? first(in: week.upperBound..<horizon) { return next }

            // One-offs can be scheduled beyond the recurrence horizon.
            let distant = events.lazy.filter { $0.recurrence == nil }.compactMap(\.start).filter(includes)
                .map { $0.date(in: timeZone) }.filter { $0 >= horizon }.min()
            guard let distant else { return nil }
            let dayEnd = CalendarDay(distant, in: timeZone).advanced(by: 1).start(in: timeZone)
            return first(in: distant..<dayEnd)
        }
    }
}
