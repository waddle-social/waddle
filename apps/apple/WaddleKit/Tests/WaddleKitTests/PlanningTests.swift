import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Private event planning")
struct PlanningTests {
    private let room = BareJID(parsing: "event-a@muc.waddle.test")!
    private let otherRoom = BareJID(parsing: "event-b@muc.waddle.test")!
    private let series = CommunityEvent(
        id: "series", uid: "uid-series", title: "Planning weekend", details: "Public description",
        organizer: bob, start: .instant(Date(timeIntervalSince1970: 100)),
        attendees: [EventAttendee(jid: bob, reply: .going)],
        recurrence: EventRecurrence(frequency: .weekly, interval: 2),
        cancelled: [.instant(Date(timeIntervalSince1970: 1_209_700))],
        changed: [
            EventOccurrenceChange(
                recurrenceStart: .instant(Date(timeIntervalSince1970: 2_419_300)), title: "Different date"
            )
        ]
    )

    private func online(account: AccountIdentity = me) -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        port.planning.roomToCreate = room
        let coordinator = SessionCoordinator(account: account, port: port)
        coordinator.status.connection = .online
        return (coordinator, port)
    }

    private func reportAffiliation(
        _ affiliation: RoomAffiliation, to session: SessionCoordinator, kind: WirePresence.Kind = .available
    ) {
        session.handle(
            .presence(
                WirePresence(
                    from: room.with(resource: session.account.nick)!, kind: kind,
                    occupant: .init(
                        affiliation: affiliation, role: .participant, realJID: nil,
                        statusCodes: kind == .unavailable ? [110, 321] : [110]
                    )
                )))
    }

    private func opened(as affiliation: RoomAffiliation) async throws -> (SessionCoordinator, FakePort) {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        port.roomMembers[room] = [RoomMember(jid: bob, nick: nil, affiliation: .member)]
        reportAffiliation(affiliation, to: session)
        try await session.openPlanning(room)
        return (session, port)
    }

    @Test func linkRetryUsesTheReturnedRoomAndDoesNotOverwriteItsPrivateOverview() async throws {
        let (session, port) = online()
        port.calendar.isOwner = true
        port.calendar.list = .success([series])
        port.calendar.publishResult = .failure(.timeout)
        await session.refreshEvents()
        port.planning.afterJoin = { [weak session] _ in
            if let session { reportAffiliation(.owner, to: session) }
        }

        await #expect(throws: PortError.timeout) { try await session.createPlanningSpace(for: series.id) }
        #expect(session.events.event(series.id)?.workspaceRoom == nil)
        #expect(port.planning.published.count == 1)

        port.calendar.publishResult = .success(())
        let linked = try await session.createPlanningSpace(for: series.id)
        #expect(linked == room)
        #expect(port.planning.createdNames == [series.title])
        #expect(port.planning.published.count == 1)
        #expect(session.events.event(series.id)?.workspaceRoom == room)
    }

    @Test func aPlanningLinkPreservesTheCalendarMasterAndItsExceptions() async throws {
        let (session, port) = online()
        port.calendar.isOwner = true
        port.calendar.list = .success([series])
        await session.refreshEvents()
        port.planning.afterJoin = { [weak session] _ in
            if let session { reportAffiliation(.owner, to: session) }
        }

        _ = try await session.createPlanningSpace(for: series.id)

        let request = try #require(port.planning.linkedEvents.first)
        #expect(request.event == series)
        let saved = try #require(session.events.event(series.id))
        #expect(saved.start == series.start)
        #expect(saved.recurrence == series.recurrence)
        #expect(saved.cancelled == series.cancelled)
        #expect(saved.changed == series.changed)
        #expect(saved.attendees == series.attendees)
        #expect(saved.organizer == series.organizer)
    }

    @Test func attendanceUsesTheAccountKeyAndLeavesThePublicCalendarAlone() async throws {
        let (session, port) = try await opened(as: .member)
        try await session.replyToPlanning(.going, in: room)
        try await session.replyToPlanning(.interested, in: room)

        let item = try #require(session.planning.workspaces[room]?.attendance.first)
        #expect(item.id == "attendance:\(me.jid)")
        #expect(item.attendance == .interested)
        #expect(session.planning.workspaces[room]?.attendance.count == 1)
        #expect(port.calendar.replies.isEmpty)
        #expect(port.planning.linkedEvents.isEmpty)
    }

    @Test func onlyOwnersCanChangeCoOrganiserAffiliation() async throws {
        let (session, port) = try await opened(as: .owner)
        try await session.changePlanningRole(.admin, of: bob, in: room)
        #expect(session.planning.workspaces[room]?.members.first?.affiliation == .admin)
        reportAffiliation(.admin, to: session)
        await #expect(throws: PortError.rejected) {
            try await session.changePlanningRole(.none, of: bob, in: room)
        }
        #expect(port.planning.affiliationWrites.map(\.affiliation) == [.admin])
    }

    @Test func revokeClearsPrivateDataAndBlocksActions() async throws {
        let (session, port) = try await opened(as: .member)
        reportAffiliation(.none, to: session, kind: .unavailable)

        #expect(session.planning.workspaces[room]?.phase == .failed)
        #expect(session.planning.workspaces[room]?.items.isEmpty == true)
        #expect(session.planning.workspaces[room]?.members.isEmpty == true)
        #expect(throws: PortError.rejected) { try session.exportPlanningCalendar(room) }
        await #expect(throws: PortError.rejected) { try await session.replyToPlanning(.going, in: room) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func aFailedInvitationDeliveryLeavesGrantedMembershipAndCanBeRetried() async throws {
        let (session, port) = try await opened(as: .owner)
        port.roomMembers[room] = []
        try await session.refreshPlanning(room)
        port.planning.inviteResult = .failure(.timeout)

        await #expect(throws: PlanningInvitationError.membershipGranted) {
            try await session.inviteToPlanning(bob, in: room)
        }
        #expect(session.planning.workspaces[room]?.members.first?.jid == bob)

        port.planning.inviteResult = .success(())
        try await session.inviteToPlanning(bob, in: room)
        #expect(port.planning.affiliationWrites.map(\.affiliation) == [.member])
        #expect(port.planning.inviteRequests.count == 2)
    }

    @Test func unlistedOrForeignInvitationsNeverRequestAJoin() async throws {
        let (session, port) = online()
        let inviter = bob.with(resource: "desktop")!
        let foreign = BareJID(parsing: "event-a@muc.attacker.test")!
        let trusted = PlanningInvitation(room: room, inviter: inviter)
        session.handle(.planningInvitation(PlanningInvitation(room: foreign, inviter: inviter)))
        session.handle(.planningInvitation(trusted))
        await eventually { port.planning.serviceLookups == 2 && session.planning.invitations.contains(trusted) }
        #expect(session.planning.invitations == [trusted])
        let unknownRoom = PlanningInvitation(room: otherRoom, inviter: inviter)
        await #expect(throws: PortError.invalidRequest) { try await session.acceptPlanningInvitation(unknownRoom) }
        await #expect(throws: PortError.invalidRequest) {
            try await session.acceptPlanningInvitation(PlanningInvitation(room: foreign, inviter: inviter))
        }
        #expect(port.joined.isEmpty)
    }

    @Test func directEntryReadsTheSavedAlertModeAndRetainsThePushOptIn() async throws {
        let (session, port) = online()
        port.planning.bookmarks = [
            PlanningBookmark(room: room, name: "Saved", mode: .always, showsMessagesInPush: true),
            PlanningBookmark(room: BareJID(parsing: "general@muc.waddle.test")!, name: "General", mode: .never),
        ]
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        reportAffiliation(.member, to: session)

        try await session.openPlanning(room)
        #expect(session.planning.workspaces[room]?.notifyMode == .always)
        #expect(session.planning.bookmarks.map(\.room) == [room])

        try await session.setPlanningNotifications(.never, in: room)
        #expect(
            port.planning.bookmarkWrites == [
                PlanningBookmark(room: room, name: "Saved", mode: .never, showsMessagesInPush: true)
            ])
    }

    @Test func aMediatedInviteWaitsForItsOwnConfirmedRoomBeforeOpening() async throws {
        let (session, port) = online()
        let invitation = PlanningInvitation(room: room, inviter: bob.with(resource: "desktop")!)
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        session.handle(.planningInvitation(invitation))
        await eventually { session.planning.invitations == [invitation] }

        let opening = Task { try await session.acceptPlanningInvitation(invitation) }
        await eventually { port.joined == [room] }
        #expect(session.planning.workspaces[room]?.phase == .loading)

        session.handle(
            .presence(
                WirePresence(
                    from: otherRoom.with(resource: me.nick)!, kind: .available,
                    occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
                )))
        #expect(session.planning.workspaces[room]?.phase == .loading)

        reportAffiliation(.member, to: session)
        #expect(try await opening.value == room)
        #expect(session.planning.workspaces[room]?.event?.title == "Private plans")
        #expect(session.planning.invitations.isEmpty)
    }

    @Test func aRejectedReadDiscardsAnOpenWorkspaceAndItsBookmark() async throws {
        let (session, port) = try await opened(as: .member)
        port.planning.bookmarks = [PlanningBookmark(room: room, name: "Private plans", mode: .onMention)]
        try await session.refreshPlanningBookmarks()
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.refreshPlanning(room) }
        #expect(session.planning.workspaces[room]?.items.isEmpty == true)
        #expect(session.planning.bookmarks.isEmpty)
    }

    @Test func accountSwitchDropsAnOldLookupAndItsPrivateData() async throws {
        let (old, port) = try await opened(as: .member)
        port.planning.fetches.isHolding = true
        let refresh = Task { try await old.refreshPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }

        await old.stop()
        let (replacement, _) = online(account: AccountIdentity(jid: bob, nick: "bob"))
        port.planning.fetches.release()
        await #expect(throws: PortError.notConnected) { try await refresh.value }
        #expect(old.planning.workspaces.isEmpty)
        #expect(old.planning.bookmarks.isEmpty)
        #expect(old.planning.invitations.isEmpty)
        #expect(replacement.planning.workspaces.isEmpty)
    }
}
