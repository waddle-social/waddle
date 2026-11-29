import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct HomeEventTests {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)
    private let zone = TimeZone(secondsFromGMT: 0)!
    private let locale = Locale(identifier: "en_GB")

    @Test func aTimedEventWithoutAnEndDoesNotHideTheNextEvent() {
        let session = makeSession()
        session.events.save(timed("Past", offset: -1_800))
        session.events.save(timed("Next", offset: 1_800))

        #expect(title(next(in: session, at: now)) == "Next")
    }

    @Test func anUnchangedTickDoesNotExpandExpiredEventsAgain() {
        let port = FakePort()
        let session = makeSession(port: port)
        for index in 0..<100 {
            session.events.save(timed("Past \(index)", offset: -7_200))
        }

        #expect(next(in: session, at: now) == .empty)
        let initialRequests = port.calendar.occurrenceRequests
        #expect(initialRequests > 0)
        #expect(next(in: session, at: now.addingTimeInterval(60)) == .empty)
        #expect(port.calendar.occurrenceRequests == initialRequests)
    }

    @Test func aTickUpdatesTheSelectedEventAtItsStoredEnd() {
        let port = FakePort()
        let session = makeSession(port: port)
        session.events.save(timed("Current", offset: -60, end: 120))
        session.events.save(timed("Next", offset: 1_800))

        #expect(title(next(in: session, at: now)) == "Current")
        let initialRequests = port.calendar.occurrenceRequests
        #expect(title(next(in: session, at: now.addingTimeInterval(60))) == "Current")
        #expect(port.calendar.occurrenceRequests == initialRequests)
        #expect(title(next(in: session, at: now.addingTimeInterval(120))) == "Next")
    }

    @Test func theNextEventTracksEditsAndIncludesDistantOneOffs() {
        let session = makeSession()
        session.events.save(.init(id: "Undated", uid: "Undated", title: "Undated"))
        session.events.save(timed("Past", offset: -7_200))
        #expect(next(in: session, at: now) == .empty)

        session.events.save(timed("Later", offset: 40_000_000))
        session.events.save(timed("Next", offset: 3_600))
        #expect(title(next(in: session, at: now)) == "Next")
        session.events.remove("Next")
        #expect(title(next(in: session, at: now)) == "Later")
    }

    @Test func theNextEventGivesAllDayEventsTheSamePriorityAsWebHome() {
        let session = makeSession()
        let tomorrow = CalendarDay(now, in: zone).advanced(by: 1)
        session.events.save(timed("Soon", offset: 600))
        session.events.save(.init(id: "all-day", uid: "all-day", title: "All day", start: .day(tomorrow)))

        #expect(title(next(in: session, at: now)) == "All day")
    }

    private func timed(_ title: String, offset: TimeInterval, end: TimeInterval? = nil) -> CommunityEvent {
        .init(
            id: title, uid: title, title: title, start: .instant(now.addingTimeInterval(offset)),
            end: end.map { .instant(now.addingTimeInterval($0)) }
        )
    }

    private func makeSession(port: FakePort = FakePort()) -> SessionCoordinator {
        SessionCoordinator(account: .init(jid: BareJID(parsing: "ana@waddle.test")!, nick: "Ana"), port: port)
    }

    private func next(in session: SessionCoordinator, at date: Date) -> HomeEvent {
        HomeEvent.next(in: session, at: date, timeZone: zone, locale: locale)
    }

    private func title(_ event: HomeEvent) -> String? {
        if case .scheduled(let title, _) = event { return title }
        return nil
    }
}
