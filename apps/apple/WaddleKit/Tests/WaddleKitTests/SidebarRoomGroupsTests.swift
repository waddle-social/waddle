import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct SidebarRoomGroupsTests {
    @Test func shownServerKeepsAStoredChoiceThatIsStillListed() {
        let domains = ["waddle.social", "rawkode.chat"]
        #expect(SidebarRoomGroups.shownServer(stored: "rawkode.chat", domains: domains, own: "waddle.social") == "rawkode.chat")
        #expect(SidebarRoomGroups.shownServer(stored: "gone.example", domains: domains, own: "waddle.social") == "waddle.social")
        #expect(SidebarRoomGroups.shownServer(stored: nil, domains: ["a.example"], own: "waddle.social") == "a.example")
        #expect(SidebarRoomGroups.shownServer(stored: nil, domains: [], own: "waddle.social") == "waddle.social")
    }

    @Test func unreadElsewhereCountsEveryServerButTheShownOne() {
        let session = session()
        session.unread.set(4, for: room("general", space: "studio").conversation)
        let groups = SidebarRoomGroups(session: session)

        #expect(groups.unreadElsewhere(shown: "waddle.test", own: "waddle.test") == 0)
        #expect(groups.unreadElsewhere(shown: "other.example", own: "waddle.test") == 4)
    }

    @Test func includesEmptySpacesAndKeepsEveryRoomInOneGroup() {
        let session = session()
        let groups = SidebarRoomGroups(session: session).groups

        #expect(groups.map(\.title) == ["Studio", "Planning", "Standalone rooms"])
        #expect(groups.map { $0.rooms.map(\.channel.name) } == [["general", "design"], [], ["lounge", "retreat", "workshop"]])
    }

    @Test func identifiesTheGroupToRevealForADirectoryRoom() {
        let session = session()
        #expect(SidebarRoomGroups.groupID(for: room("general").conversation, in: session.directory) == .space("studio"))
        #expect(SidebarRoomGroups.groupID(for: room("retreat").conversation, in: session.directory) == .standalone)
        #expect(SidebarRoomGroups.groupID(for: room("workshop").conversation, in: session.directory) == .standalone)
        #expect(SidebarRoomGroups.groupID(for: room("left").conversation, in: session.directory) == nil)
    }

    @Test func sidebarTitleUsesTheSelectedRoomsSpaceOrTheFirstSpaceByName() {
        let directory = session().directory
        #expect(SidebarRoomGroups.communityName(for: room("general").conversation, in: directory) == "Studio")
        #expect(SidebarRoomGroups.communityName(for: room("retreat").conversation, in: directory) == "Planning")
        #expect(SidebarRoomGroups.communityName(for: nil, in: directory) == "Planning")
    }

    @Test func sidebarTitleFallsBackToWaddleWhenThereAreOnlyStandaloneRooms() {
        let directory = DirectoryStore()
        directory.apply(Topology(
            spaces: [Space(id: "standalone", serviceJID: jid("rooms.waddle.test"), name: "Rooms", summary: nil)],
            channels: [room("retreat", space: "standalone")]
        ))
        #expect(SidebarRoomGroups.communityName(for: room("retreat").conversation, in: directory) == "Waddle")
    }

    @Test func rollsUpRoomCountsAndHuddleParticipantsWithoutCountingThreadRepliesTwice() throws {
        let session = session()
        let general = room("general", space: "studio")
        let design = room("design", space: "studio")
        let lounge = room("lounge")
        session.unread.liveMessage(in: general.conversation, isMine: false, mentionsMe: true)
        session.unread.liveMessage(in: general.conversation, isMine: false, mentionsMe: true)
        session.unread.liveMessage(in: design.conversation, isMine: false, mentionsMe: true)
        session.unread.set(5, for: general.conversation)
        session.unread.set(3, for: design.conversation)
        session.unread.set(9, for: lounge.conversation)
        session.applyInbox(
            InboxEntry(
                partner: general.roomJID, kind: .room, lastStanzaID: "reply", lastUpdated: 100, unread: 2, preview: nil,
                thread: .init(id: "planning", title: "Launch planning")
            ))
        for (channel, nick) in [(general, "Jo"), (general, "Ada"), (design, "Mika"), (lounge, "Priya")] {
            session.calls.groupPresence.apply(
                WirePresence(
                    from: try #require(channel.roomJID.with(resource: nick)), kind: .available,
                    groupCall: GroupCallMarker(isPreparing: false, media: CallMedia(audio: true, video: false))
                ))
        }

        let studio = try #require(SidebarRoomGroups(session: session).groups.first)
        #expect(studio.activity.unread == 8)
        #expect(studio.activity.mentions == 3)
        #expect(studio.activity.huddleParticipantCount == 3)
        #expect(studio.activity.badge == .mentions(3))
        #expect(studio.rooms.map(\.huddleParticipantCount) == [2, 1])

        session.unread.clear(general.conversation)
        #expect(SidebarRoomGroups(session: session).groups.first?.activity.badge == .mentions(1))
        session.unread.clear(design.conversation)
        #expect(SidebarRoomGroups(session: session).groups.first?.activity.badge == nil)
    }

    @Test func rollsUpAnActivityDotWhenInboxAlreadyCountedTheMessage() {
        let session = session()
        let general = room("general", space: "studio")
        session.applyInbox(InboxEntry(
            partner: general.roomJID, kind: .room, lastStanzaID: "message", lastUpdated: 100,
            unread: 0, preview: "An update"
        ))
        #expect(SidebarRoomGroups(session: session).groups.first?.activity.badge == nil)

        session.route(WireMessage(
            type: .groupchat, from: general.roomJID.with(resource: "Jo"), to: nil,
            identity: MessageIdentity(stanzaID: StanzaID(id: "message", by: general.roomJID)),
            body: "An update"
        ))
        #expect(SidebarRoomGroups(session: session).groups.first?.activity.badge == .activity)
        session.unread.set(2, for: general.conversation)
        #expect(SidebarRoomGroups(session: session).groups.first?.activity.badge == .unread(2))
        session.unread.clear(general.conversation)
        #expect(SidebarRoomGroups(session: session).groups.first?.activity.badge == nil)
    }

    @Test func selectingAnotherRoomWithAJoinableHuddleOpensItAndJoins() async throws {
        let session = session()
        let general = room("general", space: "studio")
        session.status.connection = .online
        let row = try #require(SidebarRoomGroups(session: session).groups.first?.rooms.first)
        #expect(row.selectionAction(selected: nil, in: session) == .open)

        session.calls.groupPresence.apply(WirePresence(
            from: try #require(general.roomJID.with(resource: "Jo")), kind: .available,
            groupCall: GroupCallMarker(isPreparing: false, media: CallMedia(audio: true, video: true))
        ))
        #expect(row.selectionAction(selected: nil, in: session) == .open)
        await session.discoverGroupCallService(in: general.roomJID)
        #expect(row.selectionAction(selected: nil, in: session) == .openAndJoin)
        #expect(row.selectionAction(selected: general.conversation, in: session) == .open)
        session.presence.apply(WirePresence(
            from: try #require(general.roomJID.with(resource: "Ana")), kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        ))
        #expect(row.selectionAction(selected: room("design", space: "studio").conversation, in: session) == .openAndJoin)

        #expect(await session.calls.startCall(to: jid("jo@waddle.test"), media: CallMedia(audio: true, video: false)))
        #expect(row.selectionAction(selected: nil, in: session) == .open)
        session.calls.clear()
        session.calls.groupPresence.clearRoom(general.roomJID)
        #expect(row.selectionAction(selected: nil, in: session) == .open)
    }

    @Test func aRoomWithoutAMixerDoesNotAddToItsSpacesHuddleCount() async throws {
        let general = room("general", space: "studio")
        let port = FakePort()
        port.groupCallMixers[general.roomJID] = .some(nil)
        let session = session(port: port)
        session.status.connection = .online
        session.calls.groupPresence.apply(
            WirePresence(
                from: try #require(general.roomJID.with(resource: "Jo")), kind: .available,
                groupCall: GroupCallMarker(isPreparing: false, media: CallMedia(audio: true, video: false))
            ))
        await session.discoverGroupCallService(in: general.roomJID)

        let studio = try #require(SidebarRoomGroups(session: session).groups.first)
        let row = try #require(studio.rooms.first)
        #expect(row.selectionAction(selected: nil, in: session) == .open)
        #expect(row.huddleParticipantCount == 0)
        #expect(studio.activity.huddleParticipantCount == 0)
    }

    @Test func showsAllInboxThreadsAndKeepsReplyCountsAfterReading() throws {
        let session = session()
        let general = room("general", space: "studio")
        for (id, title, preview, time, unread, replies) in [
            ("older", nil, "Earlier reply", 100, 2, 3),
            ("newer", "Release checklist", "Latest reply", 200, 2, 7),
            ("read", "Design review", "Approved", 300, 0, 11),
        ] as [(String, String?, String, Int64, Int, Int)] {
            session.applyInbox(
                InboxEntry(
                    partner: general.roomJID, kind: .room, lastStanzaID: id, lastUpdated: time, unread: unread,
                    preview: preview, thread: .init(id: id, title: title, replyCount: replies)
                ))
        }
        let first = try #require(SidebarRoomGroups(session: session).groups.first?.rooms.first)
        #expect(first.threads.map(\.title) == ["Design review", "Release checklist", "Earlier reply"])
        #expect(first.threads.map(\.replyCount) == [11, 7, 3])
        #expect(first.threads.map(\.unread) == [0, 2, 2])
        session.unread.setActiveThread(first.threads[1].key)
        session.inbox.markRead(general.roomJID, threadID: "newer")
        let read = try #require(SidebarRoomGroups(session: session).groups.first?.rooms.first)
        #expect(read.threads.map(\.title) == first.threads.map(\.title))
        #expect(read.threads.map(\.replyCount) == [11, 7, 3])
        #expect(read.threads.map(\.unread) == [0, 0, 2])
    }

    @Test func acceptsNewRepliesToAReadDiscussionWithinTheSameSecond() {
        let session = session()
        let general = room("general", space: "studio")
        for (id, replies) in [("first", 1), ("second", 2), ("first", 1)] {
            session.applyInbox(InboxEntry(
                partner: general.roomJID, kind: .room, lastStanzaID: id, lastUpdated: 100, unread: 0,
                preview: nil, thread: .init(id: "planning", title: "Planning", replyCount: replies)
            ))
        }
        let thread = SidebarRoomGroups(session: session).groups.first?.rooms.first?.threads.first
        #expect(thread?.replyCount == 2)
        #expect(thread?.unread == 0)
    }

    private func session(port: FakePort = FakePort()) -> SessionCoordinator {
        let session = SessionCoordinator(account: AccountIdentity(jid: jid("ana@waddle.test"), nick: "Ana"), port: port)
        session.directory.apply(
            Topology(
                spaces: [
                    Space(id: "studio", serviceJID: nil, name: "Studio", summary: nil),
                    Space(id: "planning", serviceJID: nil, name: "Planning", summary: nil),
                    Space(id: "standalone", serviceJID: jid("rooms.waddle.test"), name: "Rooms", summary: nil),
                ],
                channels: [
                    room("design", space: "studio", position: 2),
                    room("general", space: "studio"),
                    room("lounge"),
                    room("retreat", space: "standalone"),
                    room("workshop", space: "missing"),
                    Channel(roomJID: jid("private@rooms.waddle.test"), name: "private", isGroupDM: true),
                    Channel(roomJID: jid("left@rooms.waddle.test"), name: "left", hasLeft: true),
                ]
            ))
        return session
    }

    private func room(_ name: String, space: String? = nil, position: Int = 0) -> Channel {
        Channel(roomJID: jid("\(name)@rooms.waddle.test"), name: name, position: position, spaceID: space)
    }

    private func jid(_ value: String) -> BareJID { BareJID(parsing: value)! }
}
