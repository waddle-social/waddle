import Foundation
import Testing
import WaddleKit

struct PlanningCalendarTests {
    private let room = BareJID(parsing: "event-weekend@muc.example.org")!
    private let epoch = Date(timeIntervalSince1970: 0)

    @Test func emptyExportIsACalendarWithCRLFTerminators() {
        let text = PlanningCalendar.text(items: [], room: room, now: epoch)

        #expect(text == "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Waddle//Event Planning//EN\r\nCALSCALE:GREGORIAN\r\nEND:VCALENDAR\r\n")
    }

    @Test func exportsOverviewAndItineraryTimesInUTC() throws {
        let input = Date.ISO8601FormatStyle(timeZoneSeparator: .colon)
        let start = try input.parse("2027-02-08T00:30:00+01:00")
        let end = try input.parse("2027-02-08T02:00:00+01:00")
        let items = [
            PlanningItem(id: "event", kind: .event, title: "Weekend", startsAt: start, endsAt: end),
            PlanningItem(id: "walk", kind: .itinerary, title: "Night walk", startsAt: end),
            PlanningItem(id: "undated", kind: .itinerary, title: "Snack break"),
            PlanningItem(id: "task", kind: .task, title: "Bring a torch", startsAt: end),
        ]

        let text = PlanningCalendar.text(items: items, room: room, now: epoch)

        #expect(text.components(separatedBy: "BEGIN:VEVENT\r\n").count == 3)
        #expect(text.contains("UID:event@event-weekend@muc.example.org\r\n"))
        #expect(text.contains("DTSTAMP:19700101T000000Z\r\nDTSTART:20270207T233000Z\r\nSUMMARY:Weekend\r\nDTEND:20270208T010000Z\r\n"))
        #expect(text.contains("DTSTART:20270208T010000Z\r\nSUMMARY:Night walk\r\n"))
    }

    @Test func escapesTextAndIncludesCancelledStatus() {
        let item = PlanningItem(
            id: "event", kind: .event, title: "Drinks, dinner; after\\party",
            description: "Line 1\r\nLine 2\rLine 3\nLine 4", location: "Oslo, Norway",
            startsAt: epoch, status: .cancelled
        )

        let text = PlanningCalendar.text(items: [item], room: room, now: epoch)

        #expect(text.contains(#"SUMMARY:Drinks\, dinner\; after\\party"# + "\r\n"))
        #expect(text.contains(#"DESCRIPTION:Line 1\nLine 2\nLine 3\nLine 4"# + "\r\n"))
        #expect(text.contains(#"LOCATION:Oslo\, Norway"# + "\r\nSTATUS:CANCELLED\r\n"))
    }

    @Test func foldsBeforeSplittingAMultibyteScalar() {
        let prefix = String(repeating: "a", count: 64)
        let suffix = String(repeating: "ø", count: 36)
        let item = PlanningItem(id: "event", kind: .event, title: "\(prefix)🎉\(suffix)", startsAt: epoch)

        let text = PlanningCalendar.text(items: [item], room: room, now: epoch)

        #expect(text.contains("SUMMARY:\(prefix)\r\n 🎉\(String(suffix.dropLast()))\r\n ø\r\n"))
        #expect(text.components(separatedBy: "\r\n").allSatisfy { $0.utf8.count <= 75 })
    }
}
