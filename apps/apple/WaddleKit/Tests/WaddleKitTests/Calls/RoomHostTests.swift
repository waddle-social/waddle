import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct RoomHostTests {
    private let call = GroupCall(room: groupRoom, sid: "one", media: callAudio, join: callJoin, nick: "Alice")

    @Test func commandsRequireAnEstablishedRoomAndAnOffer() async throws {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        port.roomCommandNodes = ["urn:waddle:call:mute-all:0", "unrelated"]
        #expect(await session.roomHostCommands(for: call) == [])
        session.calls.transition(.inGroup(call))
        #expect(await session.roomHostCommands(for: call) == [.muteAll])
        session.calls.transition(.idle)
        #expect(await session.roomHostCommands(for: call) == [])
    }

    @Test func aRefusalTheRoomExplainsReachesTheHost() async throws {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.calls.transition(.inGroup(call))
        let refusal = RoomHostRefusal(reason: "Your standing in this room is not in force.")
        port.roomCommandRefusal = refusal
        #expect(await session.roomHostCommands(for: call) == [])
        await #expect(throws: refusal) {
            _ = try await session.startRoomHostCommand(.lock, in: call)
        }
        #expect(port.invocations.isEmpty)
    }

    @Test func lockAndUnlockOnlyRunWhenTheRoomOffersThatAction() async throws {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.calls.transition(.inGroup(call))
        port.roomCommandNodes = ["urn:waddle:call:lock:0", "urn:waddle:call:unlock:1"]
        let commands = await session.roomHostCommands(for: call)
        let locking = try #require(commands.first)
        #expect(locking.rawValue == "urn:waddle:call:lock:0")
        port.invokeResult = .success(.init(status: .completed, sessionID: nil, actions: [], form: nil, notes: []))
        _ = try await session.startRoomHostCommand(locking, in: call)
        port.roomCommandNodes = ["urn:waddle:call:unlock:0"]
        await #expect(throws: PortError.rejected) {
            _ = try await session.startRoomHostCommand(locking, in: call)
        }
        let updated = await session.roomHostCommands(for: call)
        let unlocking = try #require(updated.first)
        _ = try await session.startRoomHostCommand(unlocking, in: call)
        #expect(port.invocations.map { $0.command.node } == ["urn:waddle:call:lock:0", "urn:waddle:call:unlock:0"])
        #expect(port.invocations.allSatisfy { $0.command.serviceJID == groupRoom.description && $0.room == nil })
        #expect(port.submissions.isEmpty)
        port.roomCommandNodes = ["urn:waddle:call:lock:0", "urn:waddle:call:unlock:0"]
        #expect(await session.roomHostCommands(for: call) == [])
    }

    @Test func refusedJoinUsesTheMixersExplanationAndClearsPresence() async throws {
        let f = GroupFixture()
        let text = "A moderator locked this call. You can join when it is unlocked."
        f.port.groupJoinRefusal = .explained(text)
        let joining = await f.toInitiate()
        #expect(await !joining.value)
        guard case .ended("g1", let reason) = f.store.state else {
            Issue.record("A rejected room join needs a dismissible explanation.")
            return
        }
        #expect(reason.summary == text)
        #expect(f.port.callSends.suffix(2) == [
            .groupPresence(groupRoom, "alice", .init(state: .left)), .groupTerminate(groupRoom, "g1")
        ])
    }

    @Test func roomOffersRetryOnlyTransientFailuresAndStopAfterThreeAttempts() async {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.calls.transition(.inGroup(call))
        port.roomCommandNodes = ["urn:waddle:call:remove:0"]
        port.roomCommandFailures = [.timeout, .notConnected]
        #expect(await session.roomHostCommands(for: call) == [.remove])
        #expect(port.roomCommandQueries == 3)
        port.roomCommandFailures = [.rejected]
        #expect(await session.roomHostCommands(for: call) == [])
        #expect(port.roomCommandQueries == 4)
        port.roomCommandNodes = []
        #expect(await session.roomHostCommands(for: call) == [])
        #expect(port.roomCommandQueries == 5)
        port.roomCommandFailures = Array(repeating: .timeout, count: 5)
        #expect(await session.roomHostCommands(for: call) == [])
        #expect(port.roomCommandQueries == 8)
    }

    @Test func removalUsesTheOpaqueChoiceAndServerSession() async throws {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.calls.transition(.inGroup(call))
        port.roomCommandNodes = ["urn:waddle:call:remove:0"]
        let option = ExtensionFieldOption(label: "Bob", value: "server-only-target")
        let field = ExtensionCommandField(
            variable: "participant", label: nil, type: .listSingle, required: true,
            blocked: false, options: [option], values: []
        )
        port.invokeResult = .success(.init(
            status: .executing, sessionID: "opaque-session", actions: [.complete],
            form: .init(title: nil, instructions: nil, fields: [field]), notes: []
        ))
        port.submitResult = .success(.init(status: .completed, sessionID: nil, actions: [], form: nil, notes: []))
        let removal = try await session.startRoomHostCommand(.remove, in: call)
        #expect(removal.removalChoices == [option])
        #expect(port.invocations.first?.command.serviceJID == groupRoom.description)
        #expect(port.invocations.first?.room == nil)
        _ = try await session.finishRemoval(in: call, stage: removal, choice: option)
        #expect(port.submissions.first?.sessionID == "opaque-session")
        #expect(port.submissions.first?.values == [.init(variable: "participant", values: ["server-only-target"])])
        #expect(port.submissions.first?.action == .complete)
        port.roomCommandNodes = []
        await #expect(throws: PortError.self) {
            _ = try await session.finishRemoval(in: call, stage: removal, choice: option)
        }
        #expect(port.submissions.map(\.action) == [.complete, .cancel])
        let refusal = RoomHostRefusal(reason: "Your standing in this room is not in force.")
        port.roomCommandRefusal = refusal
        await #expect(throws: refusal) {
            _ = try await session.finishRemoval(in: call, stage: removal, choice: option)
        }
        #expect(port.submissions.map(\.action) == [.complete, .cancel, .cancel])
        session.calls.transition(.idle)
        await #expect(throws: PortError.self) {
            _ = try await session.finishRemoval(in: call, stage: removal, choice: option)
        }
        #expect(port.submissions.count == 3)
    }

    @Test func aRaiseSendsTheCallItsFormNamedAndOnlyALevelItOffered() async throws {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.calls.transition(.inGroup(call))
        port.roomCommandNodes = ["urn:waddle:call:waiting-room:0"]
        #expect(await session.roomHostCommands(for: call) == [.raiseWaitingRoom])
        port.invokeResult = .success(.init(
            status: .executing, sessionID: "s1", actions: [.complete, .cancel],
            form: ExtensionCommandForm(title: nil, instructions: nil, fields: [
                ExtensionCommandField(variable: "call", label: nil, type: .hidden, required: false, blocked: false, options: [], values: ["binding-1"]),
                ExtensionCommandField(
                    variable: "level", label: "Who waits", type: .listSingle, required: true, blocked: false,
                    options: [.init(label: "Everyone", value: "everyone"), .init(label: "New", value: "unheard-of")], values: []),
            ]), notes: []))
        let stage = try await session.startRoomHostCommand(.raiseWaitingRoom, in: call)
        #expect(stage.raiseChoices == [.everyone])
        await #expect(throws: PortError.rejected) { try await session.finishRaise(in: call, stage: stage, level: .outsiders) }
        #expect(port.submissions.isEmpty)
        port.submitResult = .success(.init(status: .completed, sessionID: nil, actions: [], form: nil, notes: []))
        _ = try await session.finishRaise(in: call, stage: stage, level: .everyone)
        #expect(port.submissions.last?.action == .complete)
        #expect(port.submissions.last?.values == [
            ExtensionFormValue(variable: "call", values: ["binding-1"]), ExtensionFormValue(variable: "level", values: ["everyone"])
        ])
        _ = try await session.finishRaise(in: call, stage: stage, level: nil)
        #expect(port.submissions.last?.action == .cancel)

        // Another moderator was first: the form is given back, and the button is stale.
        port.submitFailure = RaiseRefusal.alreadyHigher
        let sent = port.submissions.count
        await #expect(throws: RaiseRefusal.alreadyHigher) { try await session.finishRaise(in: call, stage: stage, level: .everyone) }
        #expect(port.submissions.dropFirst(sent).map(\.action) == [.complete, .cancel])
        port.roomCommandNodes = []
        await #expect(throws: RaiseRefusal.notOffered) { try await session.startRoomHostCommand(.raiseWaitingRoom, in: call) }
    }

    /// The change is announced while the first question is still out.
    @Test func aLevelChangedWhileItIsReadIsReadAgain() async {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        port.waitingRoomLevel = .outsiders
        port.onWaitingRoomLevelRead = {
            port.onWaitingRoomLevelRead = nil
            port.waitingRoomLevel = .everyone
            session.handle(.roomConfigurationChanged(groupRoom))
            for _ in 0..<50 { await Task.yield() }
        }
        await session.readWaitingRoomLevel(of: groupRoom)
        await eventually { session.waitingRoomLevels[groupRoom] == .everyone }
        #expect(session.waitingRoomLevels == [groupRoom: .everyone])
    }

    @Test func theRoomsLevelIsReadAgainWhenItsConfigurationChanged() async {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        port.waitingRoomLevel = .outsiders
        session.handle(.roomConfigurationChanged(groupRoom))
        #expect(session.waitingRoomLevels.isEmpty)
        await session.readWaitingRoomLevel(of: groupRoom)
        #expect(session.waitingRoomLevels == [groupRoom: .outsiders])
        port.waitingRoomLevel = .everyone
        session.handle(.roomConfigurationChanged(groupRoom))
        await eventually { session.waitingRoomLevels[groupRoom] == .everyone }
        #expect(session.waitingRoomLevels == [groupRoom: .everyone])
    }

    @Test func lateRoomNoticesNeverCreateAConversationAndDoNotHidePeerMessages() {
        let session = SessionCoordinator(account: me, port: FakePort())
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: groupRoom, name: "general")]))
        var message = directMessage("Removed", from: jid(groupRoom.description), to: callOwn, id: "personal")
        message.type = .normal
        message.callNotice = CallServiceNotice(
            code: "removed-by-moderator", from: groupRoom, to: callOwn, isBroadcast: false, text: "Removed"
        )
        session.route(message)
        session.route(message)
        #expect(session.directory.directConversations.isEmpty)
        #expect(session.calls.hostNotice == nil)
        var peer = directMessage("hello", from: callPeer, to: callOwn, id: "ordinary")
        peer.callNotice = CallServiceNotice(
            code: "removed-by-moderator", from: callPeer.bare, to: callOwn, isBroadcast: false, text: "hello"
        )
        session.route(peer)
        #expect(session.directory.directConversations.first?.peer == callPeer.bare)
    }

    @Test func lateDirectCallEndDoesNotOpenAConversationWithTheService() {
        let session = SessionCoordinator(account: me, port: FakePort())
        let service = jid(callPeer.bare.domain)
        for code in ["call-ended-by-owner", "call-ended-by-operator"] {
            var message = directMessage("Call ended", from: service, to: callOwn, id: code)
            message.type = .normal
            message.callNotice = CallServiceNotice(
                code: code, from: service.bare, to: callOwn, isBroadcast: false,
                text: "Call ended", initiator: callPeer.bare, sid: "previous"
            )
            session.route(message)
        }
        #expect(session.calls.hostNotice == nil)
        #expect(session.directory.directConversations.isEmpty)

        var ordinary = directMessage("hello", from: callPeer, to: callOwn, id: "ordinary")
        ordinary.type = .normal
        ordinary.callNotice = CallServiceNotice(
            code: "call-ended-by-owner", from: callPeer.bare, to: callOwn, isBroadcast: false,
            text: "hello", initiator: callPeer.bare, sid: "previous"
        )
        session.route(ordinary)
        #expect(session.directory.directConversations.first?.peer == callPeer.bare)
    }

    @Test func onlyThisRoomsPersonalNoticeReachesThisDevice() {
        let fixture = CallFixture()
        defer { withExtendedLifetime(fixture) {} }
        let store = fixture.store
        store.transition(.inGroup(call))
        let notice = CallServiceNotice(
            code: "muted-by-moderator", from: groupRoom, to: callOwn, isBroadcast: false, text: "Ada muted you."
        )
        store.receiveNotice(notice)
        #expect(store.hostNotice == "Ada muted you.")
        store.setGroupMarkers(muted: false)
        #expect(store.hostNotice == nil)
        store.receiveNotice(notice)
        store.transition(.ended(sid: call.sid, reason: .finished(nil)))
        #expect(store.hostNotice == nil)
        store.transition(.idle)
        store.transition(.inGroup(call))
        store.receiveNotice(CallServiceNotice(
            code: "removed-by-moderator", from: groupRoom, to: callPeer, isBroadcast: false, text: "Wrong device"
        ))
        store.receiveNotice(CallServiceNotice(
            code: "removed-by-moderator", from: callPeer.bare, to: callOwn, isBroadcast: false, text: "Wrong sender"
        ))
        #expect(store.hostNotice == nil)
        store.transition(.ended(sid: call.sid, reason: .finished(nil)))
        store.receiveNotice(CallServiceNotice(
            code: "call-ended-by-owner", from: groupRoom, to: callOwn, isBroadcast: true, text: "The owner ended this call."
        ))
        #expect(store.hostNotice == "The owner ended this call.")
    }

    @Test func directCallRequiresTheInitiatorsDomainAndExactSID() throws {
        let fixture = CallFixture()
        defer { withExtendedLifetime(fixture) {} }
        let store = fixture.store
        let join = CallJoin(url: callJoin.url, room: "bob@waddle.test::one", identity: callOwn.description, token: "")
        store.transition(.active(ActiveCall(peer: callPeer, sid: "one", media: callAudio, join: join, initiator: callPeer)))
        let service = try #require(BareJID(parsing: "waddle.test"))
        let stale = CallServiceNotice(
            code: "call-ended-by-owner", from: service, to: callOwn, isBroadcast: false,
            text: "Stale", initiator: callPeer.bare, sid: "previous"
        )
        #expect(!store.receiveNotice(stale))
        #expect(store.hostNotice == nil)
        let valid = CallServiceNotice(
            code: "call-ended-by-operator", from: service, to: callOwn, isBroadcast: false,
            text: "An operator ended the call.", initiator: callPeer.bare, sid: "one"
        )
        #expect(store.receiveNotice(valid))
        store.transition(.ended(sid: "one", reason: .finished(nil)))
        #expect(store.hostNotice == "An operator ended the call.")
    }
}
