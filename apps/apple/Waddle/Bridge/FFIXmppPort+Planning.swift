import Foundation
import WaddleKit

extension FFIXmppPort {
    func fetchPlanningRoster(in room: BareJID) async throws -> (members: [RoomMember], hasOrganiserTiers: Bool) {
        try await readMemberTiers(in: room)
    }

    func fetchPlanningItems(in room: BareJID) async throws -> [PlanningItem] {
        do {
            return try await client.eventPlanningItems(roomJid: room.description).map(FFIInbound.planningItem)
        } catch let WaddleError.Stanza(condition, _) {
            // The protected read denies outsiders and rejects a missing room.
            // Other stanza errors can be transient, including storage failures.
            throw condition == "forbidden" || condition == "item-not-found" ? PortError.rejected : PortError.failed
        } catch {
            throw FFIOutbound.portError(error)
        }
    }

    func publishPlanningItem(_ item: PlanningItem, in room: BareJID) async throws -> PlanningItem {
        let published = try await mappingPortErrors {
            try await client.eventPlanningPublish(roomJid: room.description, item: FFIOutbound.planningItem(item))
        }
        return FFIInbound.planningItem(published)
    }

    func planningRoomService() async throws -> BareJID {
        let services = try await mappingPortErrors { try await client.accountServices() }
        guard let muc = FFIInbound.bareJID(services.discoveredMuc), muc.localpart == nil else {
            throw PortError.rejected
        }
        return muc
    }
}

extension FFIInbound {
    static func planningItem(_ item: WaddlePlanningItem) -> PlanningItem {
        PlanningItem(
            id: item.id, kind: planningKind(item.kind), author: bareJID(item.author),
            title: item.title, description: item.description, url: item.url,
            category: item.category, location: item.location, timezone: item.timezone,
            startsAt: item.startsAt.map(date(milliseconds:)), endsAt: item.endsAt.map(date(milliseconds:)),
            assignee: bareJID(item.assignee), completed: item.completed, pinned: item.pinned,
            amountMinor: item.amountMinor, currency: item.currency, participants: item.participants.compactMap(bareJID),
            options: item.options.map { PlanningOption(id: $0.id, label: $0.label) },
            selections: item.selections, subject: item.subject,
            attendance: item.attendance.map(planningAttendance), status: item.status.map(planningStatus)
        )
    }

    private static func planningKind(_ kind: WaddlePlanningKind) -> PlanningKind {
        switch kind {
        case .event: .event
        case .link: .link
        case .task: .task
        case .itinerary: .itinerary
        case .decision: .decision
        case .travel: .travel
        case .expense: .expense
        case .poll: .poll
        case .vote: .vote
        case .attendance: .attendance
        }
    }

    private static func planningAttendance(_ attendance: WaddleAttendanceStatus) -> PlanningAttendance {
        switch attendance {
        case .invited: .invited
        case .interested: .interested
        case .going: .going
        case .declined: .declined
        }
    }

    private static func planningStatus(_ status: WaddlePlanningStatus) -> PlanningStatus {
        switch status {
        case .proposed: .proposed
        case .confirmed: .confirmed
        case .cancelled: .cancelled
        }
    }
}

extension FFIOutbound {
    static func planningItem(_ item: PlanningItem) -> WaddlePlanningItem {
        WaddlePlanningItem(
            id: item.id, kind: planningKind(item.kind), author: item.author?.description,
            title: item.title, description: item.description, url: item.url,
            category: item.category, location: item.location, timezone: item.timezone,
            startsAt: item.startsAt.map(milliseconds), endsAt: item.endsAt.map(milliseconds),
            assignee: item.assignee?.description, completed: item.completed, pinned: item.pinned,
            amountMinor: item.amountMinor, currency: item.currency, participants: item.participants.map(\.description),
            options: item.options.map { WaddlePlanningOption(id: $0.id, label: $0.label) },
            selections: item.selections, subject: item.subject,
            attendance: item.attendance.map(planningAttendance), status: item.status.map(planningStatus)
        )
    }

    private static func planningKind(_ kind: PlanningKind) -> WaddlePlanningKind {
        switch kind {
        case .event: .event
        case .link: .link
        case .task: .task
        case .itinerary: .itinerary
        case .decision: .decision
        case .travel: .travel
        case .expense: .expense
        case .poll: .poll
        case .vote: .vote
        case .attendance: .attendance
        }
    }

    private static func planningAttendance(_ attendance: PlanningAttendance) -> WaddleAttendanceStatus {
        switch attendance {
        case .invited: .invited
        case .interested: .interested
        case .going: .going
        case .declined: .declined
        }
    }

    private static func planningStatus(_ status: PlanningStatus) -> WaddlePlanningStatus {
        switch status {
        case .proposed: .proposed
        case .confirmed: .confirmed
        case .cancelled: .cancelled
        }
    }
}
