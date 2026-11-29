import Foundation

public struct PlanningBookmark: Hashable, Sendable, Identifiable {
    public var id: BareJID { room }
    public let room: BareJID
    public let name: String?
    public let mode: NotifyMode?
    public let showsMessagesInPush: Bool
    public let autojoin: Bool
    var hasLeft: Bool { !autojoin && mode == .never }

    public init(
        room: BareJID, name: String?, mode: NotifyMode?, showsMessagesInPush: Bool = false, autojoin: Bool = false
    ) {
        self.room = room
        self.name = name
        self.mode = mode
        self.showsMessagesInPush = showsMessagesInPush
        self.autojoin = autojoin
    }

    func withoutPrivateTitle() -> Self {
        Self(room: room, name: nil, mode: mode, showsMessagesInPush: showsMessagesInPush, autojoin: autojoin)
    }
}

public struct PlanningInvitation: Hashable, Sendable, Identifiable {
    public var id: BareJID { room }
    public let room: BareJID
    public let inviter: JID
    public let reason: String?

    public init(room: BareJID, inviter: JID, reason: String? = nil) {
        self.room = room
        self.inviter = inviter
        self.reason = reason
    }
}

public struct PlanningWorkspace: Hashable, Sendable {
    public enum Phase: Hashable, Sendable {
        case loading, ready, failed
    }

    public let phase: Phase
    public internal(set) var items: [PlanningItem]
    public internal(set) var members: [RoomMember]
    public internal(set) var affiliation: RoomAffiliation
    public internal(set) var notifyMode: NotifyMode
    static let defaultNotifyMode = NotifyMode.roomDefault(isPrivate: true)

    public init(
        phase: Phase, items: [PlanningItem] = [], members: [RoomMember] = [],
        affiliation: RoomAffiliation = .none, notifyMode: NotifyMode? = nil
    ) {
        self.phase = phase
        self.items = items
        self.members = members
        self.affiliation = affiliation
        self.notifyMode = notifyMode ?? Self.defaultNotifyMode
    }

    public var event: PlanningItem? { items.first { $0.id == "event" && $0.kind == .event } }
    public var attendance: [PlanningItem] { items.filter { $0.kind == .attendance } }
    public var canAccess: Bool { phase == .ready && affiliation.allowsPlanningAccess }
    public var canOrganise: Bool { canAccess && (affiliation == .owner || affiliation == .admin) }
    public var isOwner: Bool { canAccess && affiliation == .owner }

    public func mayChangeRole(of member: RoomMember, account: BareJID) -> Bool {
        isOwner && member.jid != account && (member.affiliation == .member || member.affiliation == .admin)
    }

    public func mayRemove(_ member: RoomMember, account: BareJID) -> Bool {
        canOrganise && member.jid != account
            && (member.affiliation == .member || (isOwner && member.affiliation == .admin))
    }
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
