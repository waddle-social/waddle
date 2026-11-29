import Foundation

/// Draft for one overview window, whose workspace is revalidated when it resumes.
public struct PlanningOverviewEditing {
    public enum Suspension: Equatable {
        case offline, checking, unconfirmed
    }

    public var draft: PlanningOverviewDraft?

    public init() {}

    public func visibleDraft(in workspace: PlanningWorkspace?) -> PlanningOverviewDraft? {
        guard let workspace, draft?.canResume(in: workspace) == true else { return nil }
        return draft
    }

    public static func suspension(
        connection: ConnectionStatus, workspace: PlanningWorkspace?, loadFailed: Bool
    ) -> Suspension {
        if connection != .online { return .offline }
        return loadFailed || workspace?.phase == .failed || workspace?.canAccess == true ? .unconfirmed : .checking
    }

    public mutating func discardExpiredDraft(generation: UUID?) {
        if let draft, draft.accessGeneration != generation { self.draft = nil }
    }

    public mutating func updateAccess(_ workspace: PlanningWorkspace?) {
        guard let draft, let workspace, workspace.canAccess else { return }
        if draft.accessGeneration != workspace.accessGeneration || !draft.matchesOverview(in: workspace) {
            self.draft = nil
        }
    }
}

/// A snapshot and its edits, so saving can keep other organisers' changes to untouched fields.
public struct PlanningOverviewDraft: Sendable {
    private let original: PlanningItem
    let accessGeneration: UUID
    public let isNew: Bool
    public var event: PlanningItem

    init(_ event: PlanningItem, accessGeneration: UUID, isNew: Bool) {
        original = event
        self.event = event
        self.accessGeneration = accessGeneration
        self.isNew = isNew
    }

    func canResume(in workspace: PlanningWorkspace) -> Bool {
        workspace.canOrganise && accessGeneration == workspace.accessGeneration && matchesOverview(in: workspace)
    }

    fileprivate func matchesOverview(in workspace: PlanningWorkspace) -> Bool {
        isNew ? !workspace.hasOverviewItem : workspace.event != nil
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

    func applying(to current: PlanningItem?) throws -> PlanningItem {
        guard event.id == "event", event.kind == .event, hasValidTimeZone else { throw PortError.invalidRequest }
        var latest = current ?? original
        let title = event.title.trimmingCharacters(in: .whitespacesAndNewlines)
        if title != original.title.trimmingCharacters(in: .whitespacesAndNewlines) { latest.title = title }
        if event.description != original.description { latest.description = event.description }
        if event.location != original.location { latest.location = event.location }
        let zone = editedZone
        let changedStart = event.startsAt != original.startsAt
        let changedEnd = event.endsAt != original.endsAt
        if zone != original.timezone {
            let latestZone = latest.timezone.flatMap(TimeZone.init(identifier:)) ?? .gmt
            let timeZone = zone.flatMap(TimeZone.init(identifier:)) ?? .gmt
            latest.startsAt = try resolve(
                changedStart ? event.startsAt : latest.startsAt,
                from: changedStart ? datePickerTimeZone : latestZone, in: timeZone)
            latest.endsAt = try resolve(
                changedEnd ? event.endsAt : latest.endsAt,
                from: changedEnd ? datePickerTimeZone : latestZone, in: timeZone)
            latest.timezone = zone
        } else {
            if changedStart { latest.startsAt = event.startsAt }
            if changedEnd { latest.endsAt = event.endsAt }
        }
        return latest
    }

    private func resolve(_ date: Date?, from source: TimeZone, in timeZone: TimeZone) throws -> Date? {
        guard let date, timeZone != source else { return date }
        let wallClock = CalendarDay.gregorian(source)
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
