import Foundation
import Observation

/// Somebody who waits to be let into the call of a room we moderate.
public struct CallWaiter: Hashable, Identifiable, Sendable {
    public let room: BareJID
    public let account: BareJID
    public var id: Self { self }

    public init(room: BareJID, account: BareJID) {
        self.room = room
        self.account = account
    }
}

/// A moderator's answer to somebody who waits: its XEP-0050 command on the
/// room (`server/docs/specs/call-admission.md`, "Answering").
public enum WaitAnswer: String, Sendable {
    case admit = "urn:waddle:call:admit:0"
    case deny = "urn:waddle:call:deny:0"

    func command(in room: BareJID) -> ExtensionCommand {
        ExtensionCommand(
            serviceJID: room.description, node: rawValue, name: self == .admit ? "Let in" : "Don’t let in",
            scope: .channel, composerPrefix: nil, inlineField: nil, composerExecute: false
        )
    }
}

/// The room has no such person, or nobody, on its waiting list now.
public struct NotWaiting: Error, Equatable, Sendable {
    public init() { /* nothing to add */ }
}

/// Who waits to join the calls that we moderate, as on web
/// (`call-waiting-list.ts`). The rooms tell us who starts and stops
/// waiting. Each answer goes to the room, which decides: the first
/// moderator's counts.
@MainActor @Observable public final class CallWaitingList {
    private var waiters: [CallWaiter] = []
    /// Nobody was in their call since: the room has yet to say who of them
    /// still waits. It tells nobody about waits that end with the call.
    private var unsure: Set<CallWaiter> = []
    /// Whose answer is on its way.
    public private(set) var answering: Set<CallWaiter> = []
    /// Whether the cards show the people, or only how many wait.
    public var isExpanded = true
    /// What came of the last answer, when it was not what was asked for.
    public private(set) var problem: String?

    @ObservationIgnored private let port: any CommandPort
    @ObservationIgnored private let ownJID: JID?
    @ObservationIgnored private let name: @MainActor (BareJID) -> String
    @ObservationIgnored private var expiries: [CallWaiter: Task<Void, Never>] = [:]
    @ObservationIgnored private var problemExpiry: Task<Void, Never>?
    /// A new stream makes answers to older questions void.
    @ObservationIgnored private var generation = 0
    /// How often each room's call emptied: an answer from before is about an earlier call.
    @ObservationIgnored private var emptyings: [BareJID: Int] = [:]
    /// Waits these out; tests set it. A knock waits for 5 minutes, so a lost
    /// notice must not keep it on screen for longer.
    @ObservationIgnored var sleep: @MainActor (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    private static let forgetAfter: Duration = .seconds(6 * 60)

    init(port: any CommandPort, ownJID: JID?, name: @escaping @MainActor (BareJID) -> String) {
        self.port = port
        self.ownJID = ownJID
        self.name = name
    }

    /// Who waits, longest first, in the rooms for which `isShown` holds.
    public func waiters(where isShown: (BareJID) -> Bool) -> [CallWaiter] {
        waiters.filter { !unsure.contains($0) && isShown($0.room) }
    }

    /// Takes a room's word on who waits. True for every such notice, so
    /// that none of them opens a conversation.
    func receive(_ notice: CallServiceNotice) -> Bool {
        guard notice.code == "knock-waiting" || notice.code == "knock-closed" else { return false }
        guard !notice.isBroadcast, notice.to == ownJID, let account = notice.account else { return true }
        let waiter = CallWaiter(room: notice.from, account: account)
        drop(waiter)
        guard notice.code == "knock-waiting" else { return true }
        waiters.append(waiter)
        expiries[waiter] = Task { [weak self, sleep] in
            do { try await sleep(Self.forgetAfter) } catch { return }
            self?.drop(waiter)
        }
        return true
    }

    /// The first person joined `room`'s call, or the last one left it.
    func callChanged(in room: BareJID, hasPeople: Bool) {
        let here = waiters.filter { $0.room == room }
        if !hasPeople {
            emptyings[room, default: 0] += 1
            unsure.formUnion(here)
        } else if here.contains(where: unsure.contains) {
            Task { await recheck(room) }
        }
    }

    /// A new stream: the rooms tell it again who waits.
    func clear() {
        generation += 1
        expiries.values.forEach { $0.cancel() }
        expiries.removeAll()
        waiters.removeAll()
        unsure.removeAll()
        answering.removeAll()
        report(nil)
    }

    /// Lets one person in, or turns them away.
    public func answer(_ waiter: CallWaiter, _ answer: WaitAnswer) async {
        guard waiters.contains(waiter), answering.insert(waiter).inserted else { return }
        report(nil)
        let asked = generation
        let name = name(waiter.account)
        var problem: String?
        var isAnswered = true
        do {
            if try await !submit(waiter, answer) { problem = "\(name) is no longer waiting." }
        } catch {
            isAnswered = false
            problem = switch error {
            case is NotWaiting: "\(name) can’t enter this room right now."
            case let refusal as RoomHostRefusal: refusal.reason
            default: "We couldn’t \(answer == .admit ? "let in" : "turn away") \(name). Try again."
            }
        }
        guard asked == generation else { return }
        answering.remove(waiter)
        if isAnswered { drop(waiter) }
        report(problem)
    }

    // MARK: The room's own list

    /// False when the person is not on the room's list any more. Throws
    /// `NotWaiting` when they are, and the room still takes no answer.
    private func submit(_ waiter: CallWaiter, _ answer: WaitAnswer) async throws -> Bool {
        let command = answer.command(in: waiter.room)
        guard let stage = try await open(command) else { return false }
        guard let choice = stage.choice(for: waiter.account) else {
            await abandon(stage, of: command)
            return false
        }
        do {
            let values = try stage.form?.setting([choice.value], for: Self.field).submission(for: .complete) ?? []
            let result = try await port.submitExtensionCommandForm(
                command, sessionID: stage.sessionID, values: values, action: .complete, room: nil)
            guard result.status == .completed, !result.notes.contains(where: { $0.type == .error }) else { throw PortError.rejected }
            return true
        } catch {
            await abandon(stage, of: command)
            guard error is NotWaiting else { throw error }
            // Somebody else answered, or this person may not enter the room now.
            guard let now = try await open(command) else { return false }
            await abandon(now, of: command)
            if now.choice(for: waiter.account) != nil { throw error }
            return false
        }
    }

    /// The room's waiting list as a form; nil when nobody waits there.
    private func open(_ command: ExtensionCommand) async throws -> ExtensionCommandResult? {
        do {
            return try await port.invokeExtensionCommand(command, room: nil)
        } catch is NotWaiting {
            return nil
        }
    }

    /// The call may have been empty for a moment only, or this is another
    /// one: the room says who still waits. Without an answer they stay hidden.
    private func recheck(_ room: BareJID) async {
        let asked = generation
        let emptied = emptyings[room]
        let command = WaitAnswer.admit.command(in: room)
        for pause in [0, 1, 2, 4] {
            if pause > 0 { try? await sleep(.seconds(pause)) }
            guard asked == generation, emptied == emptyings[room] else { return }
            let stage: ExtensionCommandResult?
            do { stage = try await open(command) } catch { continue }
            if let stage { await abandon(stage, of: command) }
            guard asked == generation, emptied == emptyings[room] else { return }
            for waiter in waiters where waiter.room == room && unsure.contains(waiter) {
                if stage?.choice(for: waiter.account) != nil { unsure.remove(waiter) } else { drop(waiter) }
            }
            return
        }
    }

    /// Best effort: the server expires a session nobody finishes.
    private func abandon(_ stage: ExtensionCommandResult, of command: ExtensionCommand) async {
        guard stage.sessionID != nil else { return }
        _ = try? await port.submitExtensionCommandForm(command, sessionID: stage.sessionID, values: [], action: .cancel, room: nil)
    }

    fileprivate nonisolated static let field = "person"

    private func drop(_ waiter: CallWaiter) {
        expiries.removeValue(forKey: waiter)?.cancel()
        waiters.removeAll { $0 == waiter }
        unsure.remove(waiter)
    }

    private func report(_ problem: String?) {
        problemExpiry?.cancel()
        problemExpiry = nil
        if self.problem != problem { self.problem = problem }
        guard problem != nil else { return }
        problemExpiry = Task { [weak self, sleep] in
            do { try await sleep(.seconds(8)) } catch { return }
            self?.report(nil)
        }
    }
}

private extension ExtensionCommandResult {
    /// The label is the account the room knows. The value says nothing to us.
    func choice(for account: BareJID) -> ExtensionFieldOption? {
        pendingForm?.field(CallWaitingList.field)?.options.first {
            $0.label.flatMap { BareJID(parsing: $0) } == account && !$0.value.isEmpty
        }
    }
}

extension SessionCoordinator {
    /// Who waits for the calls of the rooms we moderate now. The role only
    /// hides what we could not answer; the room checks every answer.
    public var shownCallWaiters: [CallWaiter] {
        callWaitingList.waiters { room in
            calls.groupPresence.hasCall(in: room)
                && presence.selfNicks[room].flatMap { presence.occupant(named: $0, in: room) }?.role == .moderator
        }
    }
}
