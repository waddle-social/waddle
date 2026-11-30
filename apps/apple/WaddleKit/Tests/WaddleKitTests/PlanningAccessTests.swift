import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct PlanningAccessTests {
    private let room = BareJID(parsing: "event-hidden@muc.waddle.test")!

    @Test func hiddenOverviewCanBeReadWithoutRoomPresenceOrBookmark() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]

        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.event?.title == "Private plans")
        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(session.planning.workspaces[room]?.canOrganise == false)
        #expect(port.joined.isEmpty)
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func foreignWorkspaceDoesNotSendAPlanningRead() async {
        let (session, port) = online()
        let foreign = BareJID(parsing: "event-hidden@muc.somewhere.test")!

        await #expect(throws: PortError.invalidRequest) { try await session.openPlanning(foreign) }
        #expect(port.planning.itemFetches == 0)
        #expect(port.joined.isEmpty)
    }

    @Test func anAuthorizedEmptyOverviewIsReady() async throws {
        let (session, port) = online()

        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(port.joined.isEmpty)
    }

    @Test func aDeniedRefreshClearsThePrivateOverview() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.refreshPlanning(room) }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
        await #expect(throws: PortError.rejected) {
            try await session.exportPlanningCalendar(room) { { _ in Issue.record("Export wrote despite denied access") } }
        }
        #expect(port.membershipWrites.isEmpty)
    }

    @Test(arguments: [301, 321])
    func selfRevocationClearsTheOverviewAndFencesAnOutstandingRead(status: Int) async throws {
        let (session, port) = online()
        port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Private plans", location: "Private venue")
        ]
        let occupant = JID(parsing: "\(room)/me")!
        session.handle(.presence(WirePresence(
            from: occupant, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        )))
        try await session.openPlanning(room)
        await #expect(throws: Never.self) { try await session.planningMapURL(in: room) }
        port.planning.fetches.isHolding = true
        let refresh = Task { try await session.refreshPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }

        session.handle(.presence(WirePresence(
            from: occupant, kind: .unavailable,
            occupant: .init(affiliation: status == 301 ? .outcast : RoomAffiliation.none,
                            role: RoomRole.none, realJID: nil,
                            statusCodes: [110, status])
        )))

        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
        await #expect(throws: PortError.rejected) { try await session.planningMapURL(in: room) }
        port.planning.fetches.release()
        await #expect(throws: CancellationError.self) { try await refresh.value }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
        await #expect(throws: PortError.rejected) {
            try await session.exportPlanningCalendar(room) { { _ in Issue.record("Export wrote after revocation") } }
        }
    }

    @Test func anotherOccupantsBanAndOrdinarySelfDepartureKeepPlanningReadable() async throws {
        let (session, _) = online()
        try await session.openPlanning(room)

        session.handle(.presence(WirePresence(
            from: JID(parsing: "\(room)/other")!, kind: .unavailable,
            occupant: .init(affiliation: .outcast, role: RoomRole.none, realJID: nil, statusCodes: [301])
        )))
        #expect(session.planning.workspaces[room]?.canAccess == true)

        session.handle(.presence(WirePresence(
            from: JID(parsing: "\(room)/me")!, kind: .unavailable,
            occupant: .init(affiliation: .member, role: RoomRole.none, realJID: nil, statusCodes: [110])
        )))
        #expect(session.planning.workspaces[room]?.canAccess == true)
    }

    @Test func availableSelfDemotionClearsTheOverviewAndFencesAnOutstandingRead() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        let occupant = JID(parsing: "\(room)/me")!
        session.handle(.presence(WirePresence(
            from: occupant, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        )))
        try await session.openPlanning(room)
        port.planning.fetches.isHolding = true
        let refresh = Task { try await session.refreshPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }

        session.handle(.presence(WirePresence(
            from: occupant, kind: .available,
            occupant: .init(affiliation: RoomAffiliation.none, role: .participant, realJID: nil, statusCodes: [110])
        )))

        #expect(session.presence.joinedRooms.contains(room))
        #expect(session.planning.workspaces[room]?.event == nil)
        port.planning.fetches.release()
        await #expect(throws: CancellationError.self) { try await refresh.value }
        #expect(session.planning.workspaces[room]?.event == nil)
    }

    @Test func unchangedNonmemberPresenceDoesNotInvalidateAProtectedRead() async throws {
        let (session, port) = online()
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .owner)]
        let presence = WirePresence(
            from: JID(parsing: "\(room)/me")!, kind: .available,
            occupant: .init(affiliation: RoomAffiliation.none, role: .participant, realJID: nil, statusCodes: [110])
        )
        session.handle(.presence(presence))
        try await session.openPlanning(room)

        session.handle(.presence(presence))

        #expect(session.planning.workspaces[room]?.canOrganise == true)
    }

    @Test func mapChecksReadAccessEvenWithoutRoomPresence() async throws {
        let (session, port) = online()
        port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Private plans", location: "Private venue")
        ]
        try await session.openPlanning(room)
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.planningMapURL(in: room) }
        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(port.joined.isEmpty)
    }

    @Test func mapUsesTheVenueFromTheProtectedRead() async throws {
        let (session, port) = online()
        port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Private plans", location: "Previous venue")
        ]
        try await session.openPlanning(room)
        port.planning.items[room]?[0].location = "New + different venue"

        let url = try await session.planningMapURL(in: room)

        #expect(url.absoluteString == "https://www.openstreetmap.org/search?query=New%20%2B%20different%20venue")
    }

    @Test func aCancelledMapsReadStillClearsTheOverviewOnConfirmedDenial() async throws {
        let (session, port) = online()
        port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Private plans", location: "Private venue")
        ]
        try await session.openPlanning(room)
        port.planning.fetches.isHolding = true
        let map = Task { try await session.planningMapURL(in: room) }
        await eventually { port.planning.fetches.count == 1 }

        map.cancel()
        port.planning.fetchResult = .failure(.rejected)
        port.planning.fetches.release()

        await #expect(throws: CancellationError.self) { try await map.value }
        #expect(session.planning.workspaces[room]?.phase == .failed)
    }

    @Test func destructionDiscardsAnOpenDraftEvenIfTheRoomIsRecreatedAtTheSameAddress() async throws {
        let (session, port) = online()
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .owner)]
        let event = PlanningItem(id: "event", kind: .event, title: "Old plans")
        port.planning.items[room] = [event]
        let occupant = JID(parsing: "\(room)/me")!
        session.handle(.presence(WirePresence(
            from: occupant, kind: .available,
            occupant: .init(affiliation: .owner, role: .moderator, realJID: nil, statusCodes: [110])
        )))
        try await session.openPlanning(room)
        var editor = PlanningOverviewEditing()
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.description = "Old private details"
        editor.draft = draft

        session.handle(.presence(WirePresence(
            from: occupant, kind: .unavailable,
            occupant: .init(affiliation: RoomAffiliation.none, role: RoomRole.none, realJID: nil,
                            statusCodes: [], roomDestroyed: true)
        )))
        editor.discardExpiredDraft(generation: session.planning.accessGeneration(in: room))
        #expect(editor.draft == nil)
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "New plans")]
        try await session.openPlanning(room)

        editor.updateAccess(session.planning.workspaces[room])
        #expect(editor.draft == nil)
        await #expect(throws: PortError.rejected) { try await session.savePlanningOverview(draft, in: room) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func aFailedRosterReadDropsPreviouslyVisibleOrganiserTiers() async throws {
        let (session, port) = online()
        let organiser = RoomMember(jid: me.jid, nick: nil, affiliation: .owner)
        let other = RoomMember(jid: BareJID(parsing: "other@waddle.test")!, nick: nil, affiliation: .admin)
        port.roomMembers[room] = [organiser, other]
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        #expect(session.planning.workspaces[room]?.members.count == 2)

        // After demotion the privileged tiers are denied and the member
        // request times out. The bridge throws the first tier's error.
        port.planning.hasOrganiserTiers = false
        port.planning.rosterError = .rejected
        try await session.refreshPlanning(room)

        let workspace = try #require(session.planning.workspaces[room])
        #expect(workspace.canAccess)
        #expect(workspace.event?.title == "Private plans")
        #expect(workspace.affiliation == nil)
        #expect(workspace.members.isEmpty)
        #expect(!workspace.canOrganise)
        await #expect(throws: PortError.rejected) { try await session.savePlanningStatus(.confirmed, in: room) }
        #expect(port.planning.published.isEmpty)

        port.planning.rosterError = nil
        port.roomMembers[room] = []
        try await session.refreshPlanning(room)
        #expect(session.planning.workspaces[room]?.affiliation == nil)

        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .member)]
        try await session.refreshPlanning(room)

        #expect(session.planning.workspaces[room]?.affiliation == .member)
        #expect(session.planning.workspaces[room]?.canOrganise == false)
    }

    @Test func supersedingAnotherWindowsOpenIsNotAnAccessDenial() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Stale plans")]
        port.planning.fetches.isHolding = true
        let first = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }

        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Fresh plans")]
        port.planning.fetches.isHolding = false
        let second = await Task { try await session.openPlanning(room) }.result
        port.planning.fetches.release()
        try second.get()

        await #expect(throws: CancellationError.self) { try await first.value }
        #expect(session.planning.workspaces[room]?.event?.title == "Fresh plans")
    }

    @Test func closingTheSecondWindowDoesNotLeaveTheFirstLoading() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        port.planning.fetches.isHolding = true
        let first = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        let second = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 2 }

        second.cancel()
        port.planning.fetches.release()
        _ = await first.result
        _ = await second.result

        #expect(session.planning.workspaces[room]?.event?.title == "Private plans")
    }

    @Test func aSecondWindowCanOpenWhileAnOrganiserSaves() async throws {
        let (session, port) = online()
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .owner)]
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.publishes.isHolding = true
        let save = Task { try await session.savePlanningStatus(.confirmed, in: room) }
        await eventually { port.planning.publishes.count == 1 }

        let (started, signal) = AsyncStream<Void>.makeStream()
        let second = Task {
            signal.yield(())
            signal.finish()
            try await session.openPlanning(room)
        }
        for await _ in started { break }
        port.planning.publishes.release()

        try await save.value
        try await second.value
        #expect(session.planning.workspaces[room]?.event?.status == .confirmed)
    }

    @Test func exportRefusesWhenMembershipIsRevokedWhileChoosingTheDestination() async throws {
        let (session, port) = online()
        port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Private plans", startsAt: Date(timeIntervalSince1970: 0))
        ]
        try await session.openPlanning(room)
        let readsBeforePicking = port.planning.itemFetches
        var saved: String?

        await #expect(throws: PortError.rejected) {
            try await session.exportPlanningCalendar(room) {
                #expect(port.planning.itemFetches == readsBeforePicking)
                port.planning.fetchResult = .failure(.rejected)
                return { saved = $0 }
            }
        }

        #expect(port.planning.itemFetches == readsBeforePicking + 1)
        #expect(session.planning.workspaces[room]?.phase == .failed)
        #expect(saved == nil)
    }

    @Test func cancellingTheDestinationPickerSkipsTheExportRead() async throws {
        let (session, port) = online()
        try await session.openPlanning(room)
        let readsBeforePicking = port.planning.itemFetches

        try await session.exportPlanningCalendar(room) { nil }

        #expect(port.planning.itemFetches == readsBeforePicking)
    }

    @Test func exportIncludesDatedItineraryEvenAfterTheOverviewIsRetracted() async throws {
        let (session, port) = online()
        let attendee = RoomMember(jid: me.jid, nick: nil, affiliation: .member)
        port.roomMembers[room] = [attendee]
        port.planning.items[room] = [
            PlanningItem(id: "walk", kind: .itinerary, title: "Night walk", startsAt: Date(timeIntervalSince1970: 3_600))
        ]
        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(session.planning.workspaces[room]?.members == [attendee])
        var saved: String?
        try await session.exportPlanningCalendar(room) { { saved = $0 } }
        #expect(saved?.contains("DTSTART:19700101T010000Z\r\nSUMMARY:Night walk\r\n") == true)
    }

    @Test func reopeningDoesNotExposeThePreviousOverviewWhileCheckingAccess() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.fetches.isHolding = true
        let open = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .loading))
        await #expect(throws: PortError.rejected) {
            try await session.exportPlanningCalendar(room) { { _ in Issue.record("Export wrote before access was confirmed") } }
        }

        port.planning.fetchResult = .failure(.rejected)
        port.planning.fetches.release()

        await #expect(throws: PortError.rejected) { try await open.value }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
    }

    @Test func anOpenEditorResumesItsDraftOnlyAfterOrganiserAccessIsConfirmed() async throws {
        let (session, port) = online()
        let event = PlanningItem(id: "event", kind: .event, title: "Private plans")
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .owner)]
        port.planning.items[room] = [event]
        try await session.openPlanning(room)
        var editor = PlanningOverviewEditing()
        editor.draft = try await session.beginPlanningOverviewDraft(in: room)
        let organised = session.planning.workspaces[room]
        editor.draft?.event.description = "Unsaved description"

        // The scene hides the workspace, then awaits a protected read.
        var unknownAffiliation = PlanningWorkspace(phase: .ready, items: [event])
        unknownAffiliation.accessGeneration = organised?.accessGeneration
        let pending: [PlanningWorkspace?] = [
            nil, PlanningWorkspace(phase: .loading), PlanningWorkspace(phase: .failed), unknownAffiliation,
        ]
        for workspace in pending {
            editor.updateAccess(workspace)
            #expect(editor.visibleDraft(in: workspace) == nil)
        }

        editor.updateAccess(organised)
        #expect(editor.visibleDraft(in: organised)?.event.description == "Unsaved description")

        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .member)]
        try await session.refreshPlanning(room)
        let demoted = session.planning.workspaces[room]
        editor.updateAccess(demoted)
        #expect(editor.visibleDraft(in: demoted) == nil)
        #expect(editor.draft == nil)
    }

    @Test func aLateReadCannotRestoreTheOverviewAfterDisconnect() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)

        port.planning.fetches.isHolding = true
        let refresh = Task { try await session.refreshPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        session.handle(.disconnected)
        #expect(session.planning.workspaces.isEmpty)
        port.planning.fetches.release()

        await #expect(throws: PortError.notConnected) { try await refresh.value }
        #expect(session.planning.workspaces.isEmpty)
        await session.stop()
    }

    @Test func aDisconnectedEditorShowsOfflineAndResumesAfterAProtectedRead() async throws {
        let (session, port) = online()
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .owner)]
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        var editor = PlanningOverviewEditing()
        editor.draft = try await session.beginPlanningOverviewDraft(in: room)
        editor.draft?.event.description = "Unsaved description"

        session.handle(.disconnected)
        editor.discardExpiredDraft(generation: session.planning.accessGeneration(in: room))
        let offline = session.planning.workspaces[room]
        #expect(PlanningOverviewEditing.suspension(connection: session.connection, workspace: offline, loadFailed: false)
                == .offline)
        #expect(editor.visibleDraft(in: offline) == nil)

        session.status.connection = .online
        port.planning.fetchResult = .failure(.timeout)
        await #expect(throws: PortError.timeout) { try await session.openPlanning(room) }
        editor.updateAccess(session.planning.workspaces[room])
        #expect(editor.visibleDraft(in: session.planning.workspaces[room]) == nil)

        port.planning.fetchResult = .success(())
        try await session.openPlanning(room)
        #expect(editor.visibleDraft(in: session.planning.workspaces[room])?.event.description == "Unsaved description")
        await session.stop()
    }

    @Test func aConfirmedDemotionExpiresDraftsEvenWhileTheirWindowsAreSuspended() async throws {
        let (session, port) = online()
        let owner = RoomMember(jid: me.jid, nick: nil, affiliation: .owner)
        port.roomMembers[room] = [owner]
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.location = "An organiser's venue"

        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .member)]
        try await session.refreshPlanning(room)
        #expect(session.planning.workspaces[room]?.canOrganise == false)
        port.roomMembers[room] = [owner]
        try await session.openPlanning(room)

        var editor = PlanningOverviewEditing()
        editor.draft = draft
        #expect(editor.visibleDraft(in: session.planning.workspaces[room]) == nil)
        await #expect(throws: PortError.rejected) { try await session.savePlanningOverview(draft, in: room) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func aTransientReadFailureCanBeRetriedWithoutChangingRoomState() async throws {
        let (session, port) = online()
        port.planning.fetchResult = .failure(.timeout)

        await #expect(throws: PortError.timeout) { try await session.openPlanning(room) }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))

        port.planning.fetchResult = .success(())
        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(port.joined.isEmpty)
        #expect(port.membershipWrites.isEmpty)
        #expect(port.notifySettingsWrites.isEmpty)
    }

    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let coordinator = SessionCoordinator(account: me, port: port)
        coordinator.status.connection = .online
        return (coordinator, port)
    }
}

extension PlanningAccessTests {
    @Test func explicitlyLinkedRoomDoesNotNeedAnEventPrefix() async throws {
        let (session, port) = online()
        let linked = BareJID(parsing: "summer@muc.waddle.test")!
        port.planning.items[linked] = [PlanningItem(id: "event", kind: .event, title: "Summer plans")]

        try await session.openPlanning(linked)

        #expect(port.planning.itemFetches == 1)
        #expect(session.planning.workspaces[linked]?.event?.title == "Summer plans")
        #expect(session.planning.workspaces[linked]?.canAccess == true)
    }

    @Test func serviceAddressAloneDoesNotSendAPlanningRead() async {
        let (session, port) = online()
        let service = BareJID(parsing: "muc.waddle.test")!

        await #expect(throws: PortError.invalidRequest) { try await session.openPlanning(service) }
        #expect(port.planning.itemFetches == 0)
    }
}
