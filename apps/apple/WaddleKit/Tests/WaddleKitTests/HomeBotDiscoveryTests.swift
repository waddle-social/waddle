import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct HomeBotDiscoveryTests {
    private let otherRoom = bare("other@muc.waddle.test")
    private let helper = RoomBot(jid: bare("helper@extensions.waddle.test"), name: "Helper")

    @Test func incrementalJoinsShareThePendingLookupAndKeepHomeDiscoverySerial() async {
        let port = FakePort()
        port.roomBots[room] = [helper]
        let session = coordinator(port)
        join(room, in: session)
        port.heldDirectoryVerbs = ["listRoomBots"]

        let firstLoad = Task { await session.loadHomeRoomBots() }
        await eventually { port.heldDirectoryRequests.count == 1 }
        firstLoad.cancel()

        // Reordering the directory gives a replacement scan a different first room.
        session.directory.apply(topology([otherRoom, room]))
        join(otherRoom, in: session)
        var callersStarted = 0
        let nextLoad = Task {
            callersStarted += 1
            await session.loadHomeRoomBots()
        }
        let openedRoom = Task {
            callersStarted += 1
            await session.refreshRoomBots(in: room)
        }
        await eventually { callersStarted == 2 }
        #expect(port.roomBotRequests == [room])

        port.heldDirectoryVerbs = []
        port.releaseDirectoryRequests()
        await firstLoad.value
        await nextLoad.value
        await openedRoom.value
        #expect(port.roomBotRequests == [room, otherRoom])
        #expect(session.roomBots.bots(in: room) == [helper])
    }

    @Test func rejoiningAfterReconnectRevalidatesAnEmptyDeclaration() async {
        let port = FakePort()
        let session = coordinator(port)
        join(room, in: session)
        let firstDiscovery = session.homeBotDiscovery
        await session.loadHomeRoomBots()
        #expect(port.roomBotRequests == [room])
        #expect(session.roomBots.bots(in: room).isEmpty)

        session.handle(.disconnected)
        port.roomBots[room] = [helper]
        session.handle(.connected)
        await session.readyTask?.value
        join(room, in: session)
        #expect(session.homeBotDiscovery != firstDiscovery)

        await session.loadHomeRoomBots()
        #expect(port.roomBotRequests == [room, room])
        #expect(session.roomBots.bots(in: room) == [helper])
    }

    @Test func aLookupFromTheOldStreamCannotWriteAfterReconnect() async {
        let port = FakePort()
        let session = coordinator(port)
        join(room, in: session)
        port.roomBots[room] = [helper]
        port.heldDirectoryVerbs = ["listRoomBots"]
        let firstLoad = Task { await session.loadHomeRoomBots() }
        await eventually { port.heldDirectoryRequests.count == 1 }

        session.handle(.disconnected)
        port.roomBots[room] = []
        session.handle(.connected)
        await session.readyTask?.value
        join(room, in: session)
        port.heldDirectoryVerbs = []
        port.releaseDirectoryRequests()
        await firstLoad.value

        #expect(session.roomBots.bots(in: room).isEmpty)
        await session.loadHomeRoomBots()
        #expect(port.roomBotRequests == [room, room])
    }

    private func coordinator(_ port: FakePort) -> SessionCoordinator {
        port.topology = topology([room])
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.directory.apply(port.topology)
        return session
    }

    private func topology(_ rooms: [BareJID]) -> Topology {
        .init(spaces: [], channels: rooms.enumerated().map { index, room in
            .init(roomJID: room, name: room.description, position: index)
        })
    }

    private func join(_ room: BareJID, in session: SessionCoordinator) {
        session.handle(.presence(.init(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        )))
    }
}
