import Foundation
import WaddleKit

extension FFIXmppPort {
    func fetchPlanningItems(in room: BareJID) async throws -> [PlanningItem] {
        do {
            return try await client.eventPlanningItems(roomJid: room.description).map(FFIInbound.planningItem)
        } catch WaddleError.Stanza(let condition, _) where condition == "forbidden" || condition == "not-authorized" {
            throw PlanningReadError.accessDenied
        } catch WaddleError.Stanza(let condition, _) where condition == "item-not-found" {
            throw PlanningReadError.roomNotFound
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

    func retractPlanningItem(_ id: String, from room: BareJID) async throws {
        try await mappingPortErrors {
            try await client.eventPlanningRetract(roomJid: room.description, id: id)
        }
    }

    func createPlanningRoom(named name: String) async throws -> BareJID {
        let address = try await mappingPortErrors {
            try await client.createEventRoom(name: name, privateRoom: true)
        }
        guard let room = FFIInbound.bareJID(address) else { throw PortError.failed }
        return room
    }

    func linkPlanningRoom(_ room: BareJID, to event: CommunityEvent) async throws -> CommunityEvent {
        var publicEvent = FFIOutbound.event(event)
        publicEvent.workspaceRoom = room.description
        return try await publishCalendarEvent(publicEvent)
    }

    func fetchPlanningBookmarks() async throws -> [PlanningBookmark] {
        let bookmarks = try await mappingPortErrors { try await client.fetchUserBookmarks() }
        return bookmarks.compactMap(FFIInbound.planningBookmark)
    }

    func savePlanningBookmark(
        for room: BareJID, name: String?, mode: NotifyMode, showsMessagesInPush: Bool
    ) async throws -> PlanningBookmark {
        let saved = try await saveRoomNotificationMode(mode, for: room, name: name, showsMessagesInPush: showsMessagesInPush)
        guard let bookmark = FFIInbound.planningBookmark(saved), bookmark.room == room else { throw PortError.failed }
        return bookmark
    }

    func planningRoomService() async throws -> BareJID {
        let services = try await mappingPortErrors { try await client.accountServices() }
        guard let muc = FFIInbound.bareJID(services.discoveredMuc), muc.localpart == nil else {
            throw PortError.rejected
        }
        return muc
    }

    func inviteToRoom(_ invitee: BareJID, in room: BareJID, reason: String?) async throws {
        try await mappingPortErrors {
            try await client.inviteToRoom(roomJid: room.description, inviteeJid: invitee.description, reason: reason)
        }
    }
}

extension FFIInbound {
    static func planningBookmark(_ bookmark: WaddleBookmarkItem) -> PlanningBookmark? {
        guard let room = bareJID(bookmark.jid) else { return nil }
        return PlanningBookmark(
            room: room, name: bookmark.name, mode: bookmark.notifyMode.map(notifyMode),
            showsMessagesInPush: bookmark.richPayloadOptIn, autojoin: bookmark.autojoin
        )
    }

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
