import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct BrowseRoomOpeningTests {
    @Test func opensADiscoveredRoomWithoutRejoining() async throws {
        let (session, port) = online(Channel(roomJID: room, name: "General", autojoin: false))
        let opening = BrowseRoomOpening()

        let destination = try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {})

        #expect(destination == roomConversation)
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func ignoresGroupChats() async throws {
        let (session, _) = online(Channel(roomJID: room, name: "Private", isGroupDM: true))
        let opening = BrowseRoomOpening()

        let destination = try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {})

        #expect(destination == nil)
    }

    @Test func opensALeftRoomAfterRejoining() async throws {
        let (session, port) = online()
        let opening = BrowseRoomOpening()

        let destination = try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {
            #expect(opening.joining == room)
        })

        #expect(destination == roomConversation)
        #expect(port.membershipWrites.map(\.room) == [room])
        #expect(opening.joining == nil)
    }

    @Test func doesNotOpenARoomIfBrowseRoomsDisappearedWhileRejoining() async throws {
        let (session, port) = online()
        let opening = BrowseRoomOpening()
        port.holdsTopology = true
        let pending = Task {
            try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {})
        }
        await waitForHeldTopology(port)

        opening.pageDidDisappear()
        port.releaseTopology()

        #expect(try await pending.value == nil)
        #expect(session.directory.channel(for: room)?.hasLeft == false)
    }

    @Test func checksTheCurrentScreenAfterRejoining() async throws {
        let (session, port) = online()
        let opening = BrowseRoomOpening()
        port.holdsTopology = true
        var isStillBrowsing = true
        let pending = Task {
            try await opening.open(room, using: session, isStillBrowsing: { isStillBrowsing }, willRejoin: {})
        }
        await waitForHeldTopology(port)

        isStillBrowsing = false
        port.releaseTopology()

        #expect(try await pending.value == nil)
        #expect(session.directory.channel(for: room)?.hasLeft == false)
    }

    @Test func ignoresAnotherOpenWhileRejoining() async throws {
        let (session, port) = online()
        let opening = BrowseRoomOpening()
        port.holdsTopology = true
        let pending = Task {
            try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {})
        }
        await waitForHeldTopology(port)

        let second = try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {})
        port.releaseTopology()

        #expect(second == nil)
        #expect(try await pending.value == roomConversation)
    }

    @Test func reportsADeletedRoomAndClearsThePendingJoin() async {
        let (session, port) = online()
        port.topology = .empty
        let opening = BrowseRoomOpening()

        await #expect(throws: RoomRejoinError.roomIsGone) {
            try await opening.open(room, using: session, isStillBrowsing: { true }, willRejoin: {})
        }

        #expect(opening.joining == nil)
    }

    private func online(_ channel: Channel = Channel(roomJID: room, name: "General", hasLeft: true)) -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.isSendReady = true
        port.topology = Topology(spaces: [], channels: [channel])
        session.directory.apply(port.topology)
        return (session, port)
    }

    private func waitForHeldTopology(_ port: FakePort) async {
        for _ in 0..<200 where port.heldTopology.isEmpty { await Task.yield() }
        #expect(!port.heldTopology.isEmpty)
        port.holdsTopology = false
    }
}
