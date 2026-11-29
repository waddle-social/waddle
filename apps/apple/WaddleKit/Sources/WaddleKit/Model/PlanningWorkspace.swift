public struct PlanningWorkspace: Hashable, Sendable {
    public enum Phase: Hashable, Sendable {
        case loading, ready, failed
    }

    public let phase: Phase
    public internal(set) var items: [PlanningItem]
    public let members: [RoomMember]
    /// The affiliation can be unknown while the protected items read succeeds.
    public let affiliation: RoomAffiliation?

    public init(
        phase: Phase, items: [PlanningItem] = [], members: [RoomMember] = [], affiliation: RoomAffiliation? = nil
    ) {
        self.phase = phase
        self.items = items
        self.members = members
        self.affiliation = affiliation
    }

    public var event: PlanningItem? { items.first { $0.id == "event" && $0.kind == .event } }
    public var attendance: [PlanningItem] { items.filter { $0.kind == .attendance } }
    public var canAccess: Bool { phase == .ready }
    public var canOrganise: Bool { canAccess && (affiliation == .owner || affiliation == .admin) }
}

extension RoomAffiliation {
    var allowsPlanningAccess: Bool { self == .member || isPlanningOrganiser }
    var isPlanningOrganiser: Bool { self == .owner || self == .admin }
}
