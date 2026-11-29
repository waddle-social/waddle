import Foundation

/// A snapshot and its edits, so saving can keep other organisers' changes to untouched fields.
public struct PlanningOverviewDraft: Sendable {
    private let original: PlanningItem
    public var event: PlanningItem

    public init(_ event: PlanningItem) {
        original = event
        self.event = event
    }

    /// The date pickers keep their wall-clock values while the zone field is edited.
    public var datePickerTimeZone: TimeZone {
        original.timezone.flatMap(TimeZone.init(identifier:)) ?? .gmt
    }

    public var hasValidTimeZone: Bool {
        guard let editedZone, editedZone != original.timezone else { return true }
        return TimeZone(identifier: editedZone) != nil
    }

    private var editedZone: String? {
        guard let value = event.timezone?.trimmingCharacters(in: .whitespacesAndNewlines),
              !value.isEmpty else { return nil }
        return value
    }

    func apply(to latest: inout PlanningItem) throws {
        guard event.id == "event", event.kind == .event, hasValidTimeZone else { throw PortError.invalidRequest }
        let title = event.title.trimmingCharacters(in: .whitespacesAndNewlines)
        if title != original.title.trimmingCharacters(in: .whitespacesAndNewlines) { latest.title = title }
        if event.description != original.description { latest.description = event.description }
        if event.location != original.location { latest.location = event.location }
        let zone = editedZone
        var start = event.startsAt
        var end = event.endsAt
        if zone != original.timezone {
            latest.timezone = zone
            let timeZone = zone.flatMap(TimeZone.init(identifier:)) ?? .gmt
            start = try resolve(start, in: timeZone)
            end = try resolve(end, in: timeZone)
        }
        if start != original.startsAt { latest.startsAt = start }
        if end != original.endsAt { latest.endsAt = end }
    }

    private func resolve(_ date: Date?, in timeZone: TimeZone) throws -> Date? {
        guard let date, timeZone != datePickerTimeZone else { return date }
        let wallClock = CalendarDay.gregorian(datePickerTimeZone)
            .dateComponents([.year, .month, .day, .hour, .minute, .second], from: date)
        let calendar = CalendarDay.gregorian(timeZone)
        // Start before the matching wall time in any IANA zone. A skipped or
        // repeated time cannot be saved without picking a different time.
        let before = date.addingTimeInterval(-2 * 86_400)
        guard let first = calendar.nextDate(
            after: before, matching: wallClock, matchingPolicy: .strict, repeatedTimePolicy: .first
        ), first == calendar.nextDate(
            after: before, matching: wallClock, matchingPolicy: .strict, repeatedTimePolicy: .last
        ) else { throw PortError.invalidRequest }
        let seconds = date.timeIntervalSinceReferenceDate
        return first.addingTimeInterval(seconds - floor(seconds))
    }
}
