import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// A room that keeps its own waiting list and answers the two commands.
@MainActor private final class WaitingRoomPort: CommandPort {
    /// Accounts the room has on its list, in order.
    var listed: [BareJID] = []
    /// Refuses the answer itself, after listing.
    var refusal: (any Error)?
    /// Fails to open the list this many times.
    var failures = 0
    /// Runs when an answer arrives, before it is decided.
    var onAnswer: (@MainActor () -> Void)?
    /// Runs while the list is on its way to us.
    var onOpen: (@MainActor () -> Void)?
    private(set) var answers: [String] = []
    private(set) var opened = 0
    private(set) var abandoned = 0

    func roomCallCommands(_ room: BareJID) async throws -> [String] { [] }
    func discoverExtensionCommands() async throws -> [ExtensionCommand] { [] }

    func invokeExtensionCommand(_ command: ExtensionCommand, room: BareJID?) async throws -> ExtensionCommandResult {
        #expect(command.serviceJID == groupRoom.description && room == nil)
        opened += 1
        onOpen?()
        if failures > 0 {
            failures -= 1
            throw PortError.timeout
        }
        guard !listed.isEmpty else { throw NotWaiting() }
        let options = listed.map { ExtensionFieldOption(label: $0.description, value: "opaque-\($0.localpart ?? "")") }
        return ExtensionCommandResult(
            status: .executing, sessionID: "s1", actions: [.complete, .cancel],
            form: ExtensionCommandForm(title: nil, instructions: nil, fields: [
                ExtensionCommandField(variable: "FORM_TYPE", label: nil, type: .hidden, required: false, blocked: false, options: [], values: [command.node]),
                ExtensionCommandField(variable: "person", label: nil, type: .listSingle, required: true, blocked: false, options: options, values: []),
            ]),
            notes: [])
    }

    func submitExtensionCommandForm(
        _ command: ExtensionCommand, sessionID: String?, values: [ExtensionFormValue], action: ExtensionCommandAction, room: BareJID?
    ) async throws -> ExtensionCommandResult {
        #expect(sessionID == "s1")
        if action == .cancel {
            abandoned += 1
            return ExtensionCommandResult(status: .canceled, sessionID: nil, actions: [], form: nil, notes: [])
        }
        onAnswer?()
        if let refusal { throw refusal }
        let person = values.first { $0.variable == "person" }?.values.first ?? ""
        answers.append("\(command.node) \(person)")
        listed.removeAll { person == "opaque-\($0.localpart ?? "")" }
        return ExtensionCommandResult(status: .completed, sessionID: nil, actions: [], form: nil, notes: [])
    }
}

@MainActor @Suite("Who waits for a call") struct CallWaitingListTests {
    private let port = WaitingRoomPort()
    private let bob = CallWaiter(room: groupRoom, account: callPeer.bare)
    private let carol = CallWaiter(room: groupRoom, account: bare("carol@partner.example.org"))

    private func list() -> CallWaitingList {
        let list = CallWaitingList(port: port, ownJID: callOwn) { $0.localpart ?? "" }
        list.sleep = { if $0 > .seconds(4) { try await Task.sleep(for: $0) } }
        return list
    }

    private func notice(_ code: String, _ waiter: CallWaiter, to device: JID = callOwn) -> CallServiceNotice {
        CallServiceNotice(code: code, from: waiter.room, to: device, isBroadcast: false, text: "text", account: waiter.account)
    }

    private func shown(_ list: CallWaitingList) -> [CallWaiter] { list.waiters { _ in true } }

    /// A list with both of them, whom the room has on its own list too.
    private func filled() -> CallWaitingList {
        let list = list()
        port.listed = [bob.account, carol.account]
        #expect(list.receive(notice("knock-waiting", bob)) && list.receive(notice("knock-waiting", carol)))
        return list
    }

    @Test func theRoomsNoticesSayWhoWaits() {
        let list = filled()
        #expect(shown(list) == [bob, carol])
        #expect(list.receive(notice("knock-waiting", carol)))
        #expect(shown(list) == [bob, carol])
        #expect(list.receive(notice("knock-closed", bob)))
        #expect(shown(list) == [carol])
        #expect(list.waiters { _ in false } == [])
        list.clear()
        #expect(shown(list) == [])
    }

    @Test func aNoticeForAnotherDeviceIsTakenButChangesNothing() {
        let list = list()
        #expect(list.receive(notice("knock-waiting", bob, to: callPeer)))
        #expect(!list.receive(notice("admission-granted", bob)))
        #expect(shown(list) == [])
    }

    @Test(arguments: [WaitAnswer.admit, .deny])
    func anAnswerNamesThePersonTheRoomListed(answer: WaitAnswer) async {
        let list = filled()
        await list.answer(carol, answer)
        #expect(port.answers == ["\(answer.rawValue) opaque-carol"])
        #expect(shown(list) == [bob])
        #expect(list.problem == nil && list.answering.isEmpty && port.abandoned == 0)
        list.clear()
    }

    @Test func somebodyWhoStoppedWaitingIsNotAnswered() async {
        let list = filled()
        port.listed = [carol.account]
        await list.answer(bob, .admit)
        #expect(port.answers.isEmpty && port.abandoned > 0)
        #expect(shown(list) == [carol])
        #expect(list.problem == "bob is no longer waiting.")
        list.clear()
    }

    @Test func anotherModeratorsAnswerCountsWhenItWasFirst() async {
        let list = filled()
        port.refusal = NotWaiting()
        port.onAnswer = { [port] in port.listed = [] }
        await list.answer(bob, .admit)
        #expect(shown(list) == [carol])
        #expect(list.problem == "bob is no longer waiting.")
        list.clear()
    }

    @Test func somebodyWhoMayNotEnterTheRoomGoesOnWaiting() async {
        let list = filled()
        port.refusal = NotWaiting()
        await list.answer(bob, .admit)
        #expect(shown(list) == [bob, carol])
        #expect(list.problem == "bob can’t enter this room right now.")
        list.clear()
    }

    @Test(arguments: [
        (RoomHostRefusal(reason: "The call is locked.") as any Error, "The call is locked."),
        (PortError.timeout, "We couldn’t let in bob. Try again."),
    ])
    func aRefusedAnswerSaysWhyAndKeepsThePerson(refusal: any Error, problem: String) async {
        let list = filled()
        port.refusal = refusal
        await list.answer(bob, .admit)
        #expect(shown(list) == [bob, carol])
        #expect(list.problem == problem)
        #expect(list.answering.isEmpty)
        list.clear()
    }

    /// Nobody is told about waits that end with their call.
    @Test func afterAnEmptyCallTheRoomSaysWhoStillWaits() async {
        let list = filled()
        list.callChanged(in: groupRoom, hasPeople: false)
        #expect(shown(list) == [])
        port.listed = [carol.account]
        port.failures = 2
        list.callChanged(in: groupRoom, hasPeople: true)
        await eventually { !shown(list).isEmpty }
        #expect(shown(list) == [carol])
        #expect(port.opened == 3)
        list.clear()
    }

    /// The answer to an older question is about a call that has ended since.
    @Test func aRoomsListFromBeforeTheCallEmptiedAgainIsNotTaken() async {
        let list = filled()
        list.callChanged(in: groupRoom, hasPeople: false)
        port.onOpen = { list.callChanged(in: groupRoom, hasPeople: false) }
        list.callChanged(in: groupRoom, hasPeople: true)
        await eventually { port.abandoned == 1 }
        await Task.yield()
        #expect(shown(list) == [])
        port.onOpen = nil
        port.listed = [carol.account]
        list.callChanged(in: groupRoom, hasPeople: true)
        await eventually { !shown(list).isEmpty }
        #expect(shown(list) == [carol])
        list.clear()
    }

    @Test func aLostSecondLookSaysToTryAgain() async {
        let list = filled()
        port.refusal = NotWaiting()
        port.onAnswer = { [port] in port.failures = 1 }
        await list.answer(bob, .admit)
        #expect(shown(list) == [bob, carol])
        #expect(list.problem == "We couldn’t let in bob. Try again.")
        list.clear()
    }

    /// Through the session: only a moderator sees the list, and no notice
    /// opens a conversation.
    @Test func onlyAModeratorOfTheRoomSeesWhoWaits() {
        let session = SessionCoordinator(
            account: AccountIdentity(jid: callOwn.bare, nick: "alice", resource: callOwn.resource), port: FakePort(), handlesCalls: true)
        func enter(as role: RoomRole) {
            session.handle(.presence(WirePresence(
                from: groupRoom.with(resource: "ali")!, kind: .available,
                occupant: .init(affiliation: nil, role: role, realJID: callOwn, statusCodes: [110]))))
        }
        enter(as: .moderator)
        var message = directMessage("Bob is waiting", from: jid(groupRoom.description), to: callOwn, id: "knock")
        message.type = .normal
        message.callNotice = notice("knock-waiting", bob)
        session.route(message)
        #expect(session.shownCallWaiters == [])
        session.handle(.presence(groupWire(nick: "carol", media: callAudio, realJID: carol.account.with(resource: "web"))))
        #expect(session.shownCallWaiters == [bob])
        enter(as: .participant)
        #expect(session.shownCallWaiters == [])
        #expect(session.directory.directConversations.isEmpty)
        session.callWaitingList.clear()
    }
}
