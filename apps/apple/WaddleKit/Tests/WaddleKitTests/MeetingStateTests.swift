import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// Where a meeting stands at a given moment, on the dates the shared core
/// gives (scripted here: the fake port cannot walk a rule).
@MainActor
struct MeetingStateTests {
    private let start = Date(timeIntervalSince1970: 1_800_000_000)
    private let zone = TimeZone(identifier: "Europe/Oslo")!
    private let port = FakePort()

    @Test func anEventWithoutARoomHasNowhereToMeet() {
        let event = CommunityEvent(id: "m", uid: "m", title: "Lunch", start: .instant(start))
        #expect(state(of: event, at: start) == .noRoom(event))
    }

    @Test func itOpensExactlyFifteenMinutesBefore() {
        let event = meeting(lasting: 1_800)
        let date = occurrence(of: event, at: start, lasting: 1_800)
        #expect(state(of: event, at: start - 900.001) == .upcoming(event, date))
        #expect(state(of: event, at: start - 900) == .open(event, date, hasStarted: false))
        #expect(state(of: event, at: start - 0.001) == .open(event, date, hasStarted: false))
        #expect(state(of: event, at: start) == .open(event, date, hasStarted: true))
    }

    @Test func itIsOverExactlyAtItsEnd() {
        let event = meeting(lasting: 1_800)
        let date = occurrence(of: event, at: start, lasting: 1_800)
        #expect(state(of: event, at: start + 1_799.999) == .open(event, date, hasStarted: true))
        #expect(state(of: event, at: start + 1_800) == .ended(event, date))
        #expect(state(of: event, at: start + 90 * 86_400) == .ended(event, date))
    }

    @Test(arguments: [nil, 0, -600] as [TimeInterval?])
    func withoutAUsableEndItLastsAnHour(_ length: TimeInterval?) {
        let event = meeting(lasting: length)
        let date = occurrence(of: event, at: start, lasting: length)
        #expect(state(of: event, at: start + 3_599) == .open(event, date, hasStarted: true))
        #expect(state(of: event, at: start + 3_600) == .ended(event, date))
        // The calendar's card says the same.
        #expect(date.status(at: start + 3_599) == .happeningNow)
        #expect(date.status(at: start + 3_600) == nil)
    }

    @Test func anAllDayMeetingRunsForItsLocalDay() {
        let day = CalendarDay(start, in: zone)
        let event = CommunityEvent(id: "m", uid: "m", title: "Offsite", workspaceRoom: room, start: .day(day))
        let date = EventOccurrence(eventID: "m", recurrenceStart: nil, start: .day(day), end: nil, title: "Offsite")
        let midnight = day.start(in: zone)
        #expect(state(of: event, at: midnight - 901) == .upcoming(event, date))
        #expect(state(of: event, at: midnight) == .open(event, date, hasStarted: true))
        #expect(state(of: event, at: day.advanced(by: 1).start(in: zone)) == .ended(event, date))
    }

    @Test func aMeetingYearsAwayIsStillUpcoming() {
        let event = meeting(lasting: 1_800)
        let date = occurrence(of: event, at: start, lasting: 1_800)
        #expect(state(of: event, at: start - 4 * 365 * 86_400) == .upcoming(event, date))
    }

    @Test func aSeriesLeadsToTheRunningDateThenTheNext() {
        let day: TimeInterval = 86_400
        let event = meeting(lasting: 1_800, recurrence: EventRecurrence(frequency: .daily, end: .count(3)))
        let dates = [0, day, 2 * day].map { occurrence(of: event, at: start + $0, lasting: 1_800) }
        port.calendar.occurrences[event.id] = dates
        #expect(state(of: event, at: start + 60) == .open(event, dates[0], hasStarted: true))
        #expect(state(of: event, at: start + 1_800) == .upcoming(event, dates[1]))
        #expect(state(of: event, at: start + day) == .open(event, dates[1], hasStarted: true))
        #expect(state(of: event, at: start + 2 * day + 1_800) == .ended(event, dates[2]))
    }

    /// The core leaves a cancelled date out and gives a moved one at the
    /// time it was moved to.
    @Test func aSeriesSkipsACancelledDateAndFollowsAMovedOne() {
        let day: TimeInterval = 86_400
        let movedTo = start + 2 * day + 7_200
        let event = meeting(
            lasting: 1_800, recurrence: EventRecurrence(frequency: .daily, end: .count(3)),
            cancelled: [.instant(start + day)],
            changed: [EventOccurrenceChange(recurrenceStart: .instant(start + 2 * day), start: .instant(movedTo))])
        let moved = occurrence(of: event, at: movedTo, lasting: 1_800)
        port.calendar.occurrences[event.id] = [occurrence(of: event, at: start, lasting: 1_800), moved]
        #expect(state(of: event, at: start + day) == .upcoming(event, moved))
        #expect(state(of: event, at: movedTo - 901) == .upcoming(event, moved))
        #expect(state(of: event, at: movedTo - 900) == .open(event, moved, hasStarted: false))
    }

    /// A date can be moved to before the series began.
    @Test func theLastDateHeldMayBeOneMovedAhead() {
        let event = meeting(
            lasting: 1_800, recurrence: EventRecurrence(frequency: .daily, end: .count(1)),
            changed: [EventOccurrenceChange(recurrenceStart: .instant(start), start: .instant(start - 86_400))])
        let moved = occurrence(of: event, at: start - 86_400, lasting: 1_800)
        port.calendar.occurrences[event.id] = [moved]
        #expect(state(of: event, at: start) == .ended(event, moved))
    }

    @Test func aSeriesWithEveryDateCancelledHasNoneLeft() {
        let event = meeting(
            lasting: 1_800, recurrence: EventRecurrence(frequency: .daily, end: .count(1)), cancelled: [.instant(start)])
        port.calendar.occurrences[event.id] = []
        #expect(state(of: event, at: start - 60) == .ended(event, nil))
    }

    @Test func aMeetingWithoutADateHasNoneLeft() {
        let event = CommunityEvent(id: "m", uid: "m", title: "Some day", workspaceRoom: room)
        #expect(state(of: event, at: start) == .ended(event, nil))
    }

    private func state(of event: CommunityEvent, at now: Date) -> MeetingState {
        MeetingState(of: event, in: SessionCoordinator(account: me, port: port), at: now, timeZone: zone)
    }

    private func meeting(
        lasting length: TimeInterval?, recurrence: EventRecurrence? = nil, cancelled: [CalendarMoment] = [],
        changed: [EventOccurrenceChange] = []
    ) -> CommunityEvent {
        CommunityEvent(
            id: "m", uid: "m", title: "Planning", workspaceRoom: room, start: .instant(start),
            end: length.map { .instant(start + $0) }, recurrence: recurrence, cancelled: cancelled, changed: changed)
    }

    private func occurrence(of event: CommunityEvent, at start: Date, lasting length: TimeInterval?) -> EventOccurrence {
        EventOccurrence(
            eventID: event.id, recurrenceStart: nil, start: .instant(start), end: length.map { .instant(start + $0) },
            title: event.title)
    }
}

struct MeetingCountdownTests {
    /// Monday 1 March 2027, 22:00 in Oslo.
    private let start = Date(timeIntervalSince1970: 1_803_934_800)
    private let zone = TimeZone(identifier: "Europe/Oslo")!

    /// Minutes and hours round up, so a meeting never reads as starting
    /// sooner than it does.
    @Test(arguments: [
        (20, "Starts in 1 minute"), (60, "Starts in 1 minute"), (61, "Starts in 2 minutes"),
        (45 * 60, "Starts in 45 minutes"), (90 * 60, "Starts in 90 minutes"), (90 * 60 + 1, "Starts in 2 hours"),
        (12 * 3_600, "Starts in 12 hours"), (21 * 3_600, "Starts today"), (23 * 3_600, "Starts tomorrow"),
        (46.5 * 3_600, "Starts in 2 days"),
    ] as [(TimeInterval, String)])
    func saysHowFarOffAMeetingIs(_ ahead: TimeInterval, _ text: String) {
        #expect(MeetingState.countdown(to: start, at: start - ahead, timeZone: zone) == text)
    }
}
