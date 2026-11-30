import Foundation

public enum PlanningKind: String, Hashable, Sendable {
    case event, link, task, itinerary, decision, travel, expense, poll, vote, attendance
}

public enum PlanningStatus: String, Hashable, Sendable, CaseIterable {
    case proposed, confirmed, cancelled
}

public enum PlanningAttendance: String, Hashable, Sendable {
    case invited, interested, going, declined
}

public struct PlanningOption: Hashable, Sendable, Identifiable {
    public let id: String
    public let label: String

    public init(id: String, label: String) {
        self.id = id
        self.label = label
    }
}

/// One typed item on the room's private planning node.
public struct PlanningItem: Hashable, Sendable, Identifiable {
    public let id: String
    public let kind: PlanningKind
    public var author: BareJID?
    public var title: String
    public var description: String?
    public var url: String?
    public var category: String?
    public var location: String?
    public var timezone: String?
    public var startsAt: Date?
    public var endsAt: Date?
    public var assignee: BareJID?
    public var completed: Bool
    public var pinned: Bool
    public var amountMinor: Int64?
    public var currency: String?
    public var participants: [BareJID]
    public var options: [PlanningOption]
    public var selections: [String]
    public var subject: String?
    public var attendance: PlanningAttendance?
    public var status: PlanningStatus?

    public init(
        id: String, kind: PlanningKind, author: BareJID? = nil, title: String,
        description: String? = nil, url: String? = nil, category: String? = nil,
        location: String? = nil, timezone: String? = nil, startsAt: Date? = nil, endsAt: Date? = nil,
        assignee: BareJID? = nil, completed: Bool = false, pinned: Bool = false,
        amountMinor: Int64? = nil, currency: String? = nil, participants: [BareJID] = [],
        options: [PlanningOption] = [], selections: [String] = [], subject: String? = nil,
        attendance: PlanningAttendance? = nil, status: PlanningStatus? = nil
    ) {
        self.id = id
        self.kind = kind
        self.author = author
        self.title = title
        self.description = description
        self.url = url
        self.category = category
        self.location = location
        self.timezone = timezone
        self.startsAt = startsAt
        self.endsAt = endsAt
        self.assignee = assignee
        self.completed = completed
        self.pinned = pinned
        self.amountMinor = amountMinor
        self.currency = currency
        self.participants = participants
        self.options = options
        self.selections = selections
        self.subject = subject
        self.attendance = attendance
        self.status = status
    }

    func validateOverview() throws {
        // Keep these byte limits in sync with the Rust planning payload.
        guard id == "event", kind == .event,
              !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              title.utf8.count <= 512,
              (description?.utf8.count ?? 0) <= 16_384,
              (location?.utf8.count ?? 0) <= 2_048
        else { throw PortError.invalidRequest }
        if let end = endsAt {
            guard let start = startsAt, end > start else { throw PortError.invalidRequest }
        }
    }
}
