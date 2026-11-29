public struct PlanningWorkspace: Hashable, Sendable {
    public enum Phase: Hashable, Sendable {
        case loading, ready, failed
    }

    public let phase: Phase
    public internal(set) var items: [PlanningItem]
    public let members: [RoomMember]
    public let affiliation: RoomAffiliation

    public init(
        phase: Phase, items: [PlanningItem] = [], members: [RoomMember] = [], affiliation: RoomAffiliation = .none
    ) {
        self.phase = phase
        self.items = items
        self.members = members
        self.affiliation = affiliation
    }

    public var event: PlanningItem? { items.first { $0.id == "event" && $0.kind == .event } }
    public var attendance: [PlanningItem] { items.filter { $0.kind == .attendance } }
    public var canAccess: Bool { phase == .ready && affiliation.allowsPlanningAccess }
    public var canOrganise: Bool { canAccess && (affiliation == .owner || affiliation == .admin) }
}

extension RoomAffiliation {
    var allowsPlanningAccess: Bool { self == .member || self == .admin || self == .owner }
}

extension BareJID {
    var isPlanningRoom: Bool {
        guard let localpart else { return false }
        return localpart.hasPrefix("event-") && localpart.count > "event-".count
    }
}
