import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Planning room access")
struct PlanningAccessTests {
    private let room = BareJID(parsing: "event-access@muc.waddle.test")!
    private let overview = PlanningItem(id: "event", kind: .event, title: "Private getaway")

    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        return (session, port)
    }

    private func report(
        _ affiliation: RoomAffiliation, in session: SessionCoordinator, status: Int? = nil
    ) {
        session.handle(.presence(WirePresence(
            from: room.with(resource: me.nick)!, kind: status == nil ? .available : .unavailable,
            occupant: .init(
                affiliation: affiliation, role: .participant, realJID: nil,
                statusCodes: status.map { Set([110, $0]) } ?? [110]
            )
        )))
    }

    private func opened() async throws -> (SessionCoordinator, FakePort) {
        let (session, port) = online()
        port.planning.items[room] = [overview]
        port.topology = Topology(spaces: [], channels: [
            Channel(roomJID: room, name: room.description, autojoin: false, membersOnly: true)
        ])
        report(.member, in: session)
        try await session.openPlanning(room)
        return (session, port)
    }

    @Test func missingWorkspaceAddressNeverJoins() async {
        let (session, port) = online()
        port.planning.readErrors[room] = .roomNotFound
        port.planning.afterJoin = { _ in report(.member, in: session) }
        await #expect(throws: PortError.rejected) {
            _ = try await session.openPlanning(address: room.description)
        }
        #expect(port.joined.isEmpty)
    }

    @Test func deletedInvitationNeverJoinsWhenAccepted() async {
        let (session, port) = online()
        port.planning.items[room] = [overview]
        let invitation = PlanningInvitation(room: room, inviter: bob.with(resource: "desktop")!)
        session.handle(.roomInvitation(RoomInvitation(room: room, inviter: invitation.inviter)))
        await eventually { session.planning.invitations == [invitation] }
        port.planning.items.removeValue(forKey: room)
        port.planning.readErrors[room] = .roomNotFound
        port.planning.afterJoin = { _ in report(.member, in: session) }

        await #expect(throws: PortError.rejected) {
            _ = try await session.acceptPlanningInvitation(invitation)
        }
        #expect(port.joined.isEmpty)
        #expect(session.planning.invitations.isEmpty)
    }

    @Test func invitationRacingDeletionRejectsTheRoomCreatedByItsJoin() async {
        let (session, port) = online()
        port.planning.items[room] = [overview]
        let invitation = PlanningInvitation(room: room, inviter: bob.with(resource: "desktop")!)
        session.handle(.roomInvitation(RoomInvitation(room: room, inviter: invitation.inviter)))
        await eventually { session.planning.invitations == [invitation] }
        port.planning.afterJoin = { _ in
            session.handle(.presence(WirePresence(
                from: room.with(resource: "assigned-nick")!, kind: .available,
                occupant: .init(affiliation: .owner, role: .moderator, realJID: nil, statusCodes: [110, 201, 210])
            )))
        }

        await #expect(throws: PortError.rejected) { _ = try await session.acceptPlanningInvitation(invitation) }
        #expect(port.joined == [room])
        await eventually { port.leavePresences == [room] }
        #expect(port.leavePresences == [room])
        #expect(!session.presence.joinedRooms.contains(room))
        #expect(session.planning.workspaces[room]?.items.isEmpty == true)
        #expect(session.planning.invitations.isEmpty)
        #expect(throws: PortError.rejected) { _ = try session.exportPlanningCalendar(room) }
    }

    @Test func openingLoadsTheOverviewReadAfterAdmission() async throws {
        let (session, port) = online()
        port.planning.items[room] = [overview]
        let updated = PlanningItem(id: "event", kind: .event, title: "Updated after joining")
        port.planning.afterJoin = { _ in
            port.planning.items[room] = [updated]
            report(.member, in: session)
        }

        try await session.openPlanning(room)
        #expect(session.planning.workspaces[room]?.event == updated)
    }

    @Test func aSecondJoinReplyCannotKeepAnAccidentallyCreatedRoom() async {
        let (session, port) = online()
        port.planning.items[room] = [overview]
        port.planning.afterJoin = { _ in
            session.handle(.presence(WirePresence(
                from: room.with(resource: me.nick)!, kind: .available,
                occupant: .init(affiliation: .owner, role: .moderator, realJID: nil, statusCodes: [110, 201])
            )))
            // A second join went out before the acknowledgement from the first.
            report(.owner, in: session)
        }

        await #expect(throws: PortError.rejected) { try await session.openPlanning(room) }
        await eventually { port.leavePresences == [room] }
        #expect(port.leavePresences == [room])
        #expect(!session.presence.joinedRooms.contains(room))
    }

    @Test func refreshRetriesAnInvitationAfterAnOverviewTimeout() async throws {
        let (session, port) = online()
        let invitation = PlanningInvitation(room: room, inviter: bob.with(resource: "desktop")!)
        port.planning.items[room] = [overview]
        port.planning.fetchResult = .failure(.timeout)
        session.handle(.roomInvitation(RoomInvitation(room: room, inviter: invitation.inviter)))
        await eventually { port.planning.itemFetches == 1 }
        #expect(port.planning.itemFetches == 1)
        #expect(session.planning.invitations.isEmpty)

        port.planning.fetchResult = .success(())
        try await session.refreshPlanningBookmarks()

        #expect(session.planning.invitations == [invitation])
        #expect(port.planning.itemFetches == 2)
        #expect(port.joined.isEmpty)
    }

    @Test func reconnectRetriesAnInvitationAfterAServiceTimeout() async {
        let (session, port) = online()
        let invitation = PlanningInvitation(room: room, inviter: bob.with(resource: "desktop")!)
        port.planning.items[room] = [overview]
        port.planning.serviceResult = .failure(.timeout)
        session.handle(.roomInvitation(RoomInvitation(room: room, inviter: invitation.inviter)))
        await eventually { port.planning.serviceLookups == 1 }
        #expect(port.planning.serviceLookups == 1)
        #expect(session.planning.invitations.isEmpty)

        port.planning.serviceResult = .success(())
        session.handle(.disconnected)
        session.handle(.connected)
        await session.readyTask?.value

        #expect(session.planning.invitations == [invitation])
        #expect(port.planning.serviceLookups == 2)
        #expect(port.joined.isEmpty)
    }

    @Test func ordinaryEventPrefixedRoomRemainsOnDemand() async {
        let (session, port) = online()
        let invitation = RoomInvitation(room: room, inviter: bob.with(resource: "desktop")!)
        session.handle(.roomInvitation(invitation))
        await eventually { port.planning.serviceLookups == 1 }
        await session.ensureJoined(room)
        report(.none, in: session)

        #expect(session.roomInvitations == [invitation])
        #expect(session.planning.invitations.isEmpty)
        #expect(session.onDemandRooms.contains(room))
        #expect(session.presence.joinedRooms.contains(room))
    }

    @Test func rejectsChatWhenFreshDiscoveryAdvertisesOpenAdmission() async throws {
        let (session, port) = try await opened()
        session.directory.upsert(try #require(port.topology.channels.first))
        port.topology = Topology(spaces: [], channels: [
            Channel(roomJID: room, name: room.description, autojoin: false, membersOnly: false)
        ])

        await #expect(throws: PortError.rejected) { _ = try await session.openPlanningChat(room) }
        #expect(port.planning.bookmarkWrites.isEmpty)
        #expect(!session.onDemandRooms.contains(room))
        #expect(session.planning.workspaces[room]?.canAccess == true)
    }

    @Test func transientFailurePreservesBookmarksAndClearsPrivateContents() async throws {
        let (session, port) = try await opened()
        port.planning.bookmarks = [PlanningBookmark(room: room, name: overview.title, mode: nil)]
        try await session.refreshPlanningBookmarks()
        _ = try await session.openPlanningChat(room)
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.refreshPlanning(room) }
        #expect(session.planning.workspaces[room]?.items.isEmpty == true)
        #expect(session.planning.bookmarks.map(\.room) == [room])
        #expect(session.planning.bookmarks.first?.name == nil)
        #expect(session.directory.channel(for: room) == nil)
        #expect(!session.presence.joinedRooms.contains(room))
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func shutdownPreservesBookmarkAndAllowsOpeningAfterReconnect() async throws {
        let (session, port) = try await opened()
        try await session.savePlanningSpace(room)
        report(.member, in: session, status: 332)

        #expect(session.planning.workspaces[room]?.items.isEmpty == true)
        #expect(session.planning.bookmarks.map(\.room) == [room])
        #expect(port.membershipWrites.isEmpty)
        session.handle(.disconnected)
        session.handle(.connected)
        await session.readyTask?.value
        port.planning.afterJoin = { _ in report(.member, in: session) }
        try await session.openPlanning(room)
        #expect(session.planning.workspaces[room]?.event == overview)
    }

    enum ChatInterruption: CaseIterable {
        case streamLost, serviceShutdown, roomTransportLost, overviewTransportLost
    }

    @Test(arguments: ChatInterruption.allCases)
    func savedChatRestoresDirectoryDeliveryAndAlertsAfterReconnect(interruption: ChatInterruption) async throws {
        let (session, port) = try await opened()
        let chat = try await session.openPlanningChat(room)
        try await session.setPlanningNotifications(.onMention, in: room)
        port.notifySettings.modes[chat] = .onMention
        port.topology = Topology(spaces: [], channels: [
            Channel(roomJID: room, name: overview.title, autojoin: true, membersOnly: true)
        ])
        port.planning.afterJoin = { _ in report(.member, in: session) }

        switch interruption {
        case .streamLost:
            break
        case .serviceShutdown:
            report(.member, in: session, status: 332)
        case .roomTransportLost:
            report(.member, in: session, status: 333)
        case .overviewTransportLost:
            port.planning.fetchResult = .failure(.notConnected)
            await #expect(throws: PortError.notConnected) { try await session.refreshPlanning(room) }
            port.planning.fetchResult = .success(())
        }
        session.handle(.disconnected)
        #expect(session.planning.workspaces[room]?.items.isEmpty == true)
        session.handle(.connected)
        await session.readyTask?.value

        #expect(session.directory.channels.map(\.roomJID) == [room])
        #expect(port.joined == [room])
        #expect(session.presence.joinedRooms.contains(room))
        #expect(session.directory.notifyMode(for: chat) == .onMention)
        #expect(port.membershipWrites.isEmpty)

        var alerts: [IncomingAlert] = []
        session.onAlert = { alerts.append($0) }
        session.handle(.message(WireMessage(
            type: .groupchat, from: room.with(resource: "bob"), to: nil,
            identity: .init(messageID: "plain"), body: "New plan"
        )))
        var mention = WireMessage(
            type: .groupchat, from: room.with(resource: "bob"), to: nil,
            identity: .init(messageID: "mention"), body: "@alice new plan"
        )
        mention.references = [Reference(kind: .mention, uri: "xmpp:alice@waddle.test", begin: 0, end: 6)]
        session.handle(.message(mention))

        #expect(Set(session.timelines.timeline(for: chat).items.map(\.body)) == ["New plan", "@alice new plan"])
        #expect(alerts.map(\.body) == ["@alice new plan"])
    }

    @Test func planningChatMissingFromFreshDiscoveryIsNotJoinedAgain() async throws {
        let (session, port) = try await opened()
        _ = try await session.openPlanningChat(room)
        port.topology = Topology(spaces: [], channels: [])

        session.handle(.disconnected)
        session.handle(.connected)
        await session.readyTask?.value

        #expect(session.directory.channel(for: room) == nil)
        #expect(port.joined.isEmpty)
    }

    @Test func planningChatWaitsForSuccessfulDiscoveryToRejoin() async throws {
        let (session, port) = try await opened()
        _ = try await session.openPlanningChat(room)
        port.topologyFailure = .timeout
        session.directoryRetryDelays = [60]
        defer { session.cancelDirectoryRetry() }

        session.handle(.disconnected)
        session.handle(.connected)
        await session.readyTask?.value

        #expect(session.directory.channel(for: room) != nil)
        #expect(port.joined.isEmpty)
        #expect(session.directoryRetryTask != nil)

        port.topologyFailure = nil
        port.planning.afterJoin = { _ in report(.member, in: session) }
        await session.refreshDirectory(joiningOnlyNewRooms: true)

        #expect(port.joined == [room])
        #expect(session.presence.joinedRooms.contains(room))
    }

    @Test(arguments: [false, true])
    func readablePlanningChatOmittedOnReconnectRetriesDiscovery(firstLookupFails: Bool) async throws {
        let (session, port) = try await opened()
        _ = try await session.openPlanningChat(room)
        let admitted = port.topology
        port.topology = .empty
        port.planning.fetches.isHolding = true
        port.planning.afterJoin = { _ in report(.member, in: session) }
        session.directoryRetryDelays = [0]
        if firstLookupFails {
            port.topologyFailure = .timeout
            port.holdsTopology = true
        }

        session.handle(.disconnected)
        session.handle(.connected)
        if firstLookupFails {
            await eventually { port.heldTopology.count == 1 }
            port.releaseTopology()
        }
        await session.readyTask?.value
        if firstLookupFails {
            await eventually { port.heldTopology.count == 1 }
            port.holdsTopology = false
            port.topologyFailure = nil
            port.releaseTopology()
        }
        await eventually { port.planning.fetches.count == 1 }
        #expect(session.directory.channel(for: room) == nil)
        #expect(port.joined.isEmpty)

        port.topology = admitted
        port.planning.fetches.isHolding = false
        port.planning.fetches.release()
        await eventually { session.presence.joinedRooms.contains(room) }

        #expect(session.directory.channel(for: room) != nil)
        #expect(port.joined == [room])
    }

    @Test func inaccessiblePlanningChatOmittedOnReconnectIsRevoked() async throws {
        let (session, port) = try await opened()
        let chat = try await session.openPlanningChat(room)
        session.handle(.message(WireMessage(
            type: .groupchat, from: room.with(resource: "bob"), to: nil,
            identity: .init(messageID: "secret"), body: "Private discussion"
        )))
        let timeline = session.timelines.timeline(for: chat)
        #expect(timeline.items.count == 1)
        port.topology = Topology(spaces: [], channels: [])
        port.planning.readErrors[room] = .accessDenied

        session.handle(.disconnected)
        session.handle(.connected)
        await session.readyTask?.value
        await eventually { !session.canReadConversation(chat) }

        #expect(session.directory.channel(for: room) == nil)
        #expect(port.joined.isEmpty)
        #expect(timeline.items.isEmpty)
        #expect(!session.canReadConversation(chat))
        #expect(session.directoryRetryTask == nil)
    }

    @Test func bookmarkTitlesWaitForAnAffiliationGatedRead() async throws {
        let (session, port) = online()
        port.planning.bookmarks = [PlanningBookmark(room: room, name: overview.title, mode: nil)]
        port.planning.readErrors[room] = .accessDenied
        try await session.refreshPlanningBookmarks()
        #expect(session.planning.bookmarks.isEmpty)
        #expect(port.membershipWrites.isEmpty)

        port.planning.readErrors[room] = nil
        port.planning.items[room] = [overview]
        try await session.refreshPlanningBookmarks()
        #expect(session.planning.bookmarks.map(\.name) == [overview.title])
        #expect(port.joined.isEmpty)
    }

    @Test func explicitOpenRestoresARegrantedWorkspaceWithALeftBookmark() async throws {
        let (session, port) = online()
        port.planning.bookmarks = [PlanningBookmark(room: room, name: overview.title, mode: .never)]
        port.planning.items[room] = [overview]
        port.planning.afterJoin = { _ in report(.member, in: session) }

        try await session.openPlanning(room)
        #expect(port.membershipWrites.map(\.membership) == [.joined(notifyMode: .never)])
        #expect(session.planning.bookmarks.first?.autojoin == true)
        #expect(session.planning.workspaces[room]?.canAccess == true)
    }

    @Test func revocationEmptiesAnOpenChatAndInvalidatesItsPendingHistory() async throws {
        let (session, port) = try await opened()
        let chat = try await session.openPlanningChat(room)
        let live = WireMessage(
            type: .groupchat, from: room.with(resource: "bob"), to: nil,
            identity: .init(messageID: "secret"), body: "Private discussion"
        )
        session.handle(.message(live))
        let timeline = session.timelines.timeline(for: chat)
        #expect(timeline.items.count == 1)
        let entry = InboxEntry(
            partner: room, kind: .room, lastStanzaID: "secret", lastUpdated: 1,
            unread: 0, preview: "Private inbox preview"
        )
        session.handle(.inboxPush(entry))
        port.holdsHistory = true
        port.historyPages = [ArchivePage(messages: [live], first: nil, isComplete: true)]
        let screen = Task { await session.open(chat, screen: .init()) }
        await eventually { port.heldHistory.count == 1 }
        #expect(session.visibleConversation == chat)
        session.pendingInboxReads[.init(partner: room, threadID: nil)] = .init(covered: "secret")
        session.pendingDisplayed.insert(chat)

        report(.none, in: session, status: 321)
        #expect(session.visibleConversation == nil)
        #expect(timeline.items.isEmpty)
        #expect(session.inbox.entry(for: room) == nil)
        #expect(session.pendingInboxReads.isEmpty)
        #expect(session.pendingDisplayed.isEmpty)

        port.releaseHistory()
        await screen.value
        session.handle(.message(live))
        session.handle(.inboxPush(entry))
        #expect(timeline.items.isEmpty)
        #expect(session.history.state(of: chat) == HistoryState())
        #expect(session.inbox.entry(for: room) == nil)
        await eventually { port.membershipWrites.map(\.membership) == [.left] }
        #expect(port.membershipWrites.map(\.membership) == [.left])
    }
}
