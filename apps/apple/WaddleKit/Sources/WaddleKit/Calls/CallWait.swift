import Foundation
import Observation

/// Our own place in a room call's waiting room: from the refused join, over
/// the knock, to the call itself or the reason there is none. One wait at a
/// time, as on web (`call-wait.ts`).
///
/// The server's answer decides. A notice brings it at once; the knock is
/// read again after a reconnect, and when the wait should have run out.
@MainActor @Observable public final class CallWait {
    public enum Phase: Hashable, Sendable {
        /// The knock is on its way.
        case asking
        case waiting
        /// Let in, and on our way into the call.
        case joining
        /// Let in, but not joined: another call is going on, or the wait was long ago.
        case admitted
        case denied(String?)
        case unanswered
        case ended
        /// The knock itself was refused or failed.
        case failed(String)

        /// Nothing to do but wait: for the room to decide, or for the call.
        public var isOpen: Bool { self == .asking || self == .waiting || self == .joining }
    }

    public struct Held: Hashable, Sendable {
        public let call: HeldCall
        public var phase: Phase

        public init(call: HeldCall, phase: Phase) {
            self.call = call
            self.phase = phase
        }
    }

    public private(set) var held: Held?

    /// How long things take; tests set it.
    struct Timing {
        /// How long a knock waits at most (call-admission.md, "Limits").
        var limit: TimeInterval = 5 * 60
        /// How long after its end an answer may take before we ask for it.
        var answerGrace: TimeInterval = 5
        /// How often we look after a wait whose state or device is in doubt.
        var lookAgain: TimeInterval = 30
        var retries: [TimeInterval] = [1, 2, 4, 8]
        var now: @MainActor () -> Date = { Date() }
        var sleep: @MainActor (TimeInterval) async throws -> Void = { try await Task.sleep(for: .seconds($0)) }
    }

    private enum Question { case knock, look }
    private enum Answer {
        case here(KnockStatus)
        /// Still waiting, but the room did not move the wait to this device.
        case elsewhere(until: Date)
    }

    @ObservationIgnored var timing = Timing()
    /// Joins a call that let us in. It asks back before it starts, as
    /// somebody may have given up meanwhile.
    @ObservationIgnored var join: @MainActor (HeldCall, _ isWanted: @escaping @MainActor () -> Bool) async -> Void = { _, _ in }
    /// Another call is going on, on this account or another.
    @ObservationIgnored var isBusy: @MainActor () -> Bool = { false }

    @ObservationIgnored private let port: any CallPort
    @ObservationIgnored private let ownJID: @MainActor () -> JID?
    /// Every change of the wait makes answers to older questions void.
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var questions: Task<Void, Never>?
    /// When a wait that the room confirmed is over by our clock.
    @ObservationIgnored private var deadline: Date?
    @ObservationIgnored private var isStreamLost = false
    /// A join refused right after we were let in must not knock for ever.
    /// The generation that such a join began in, while it runs.
    @ObservationIgnored private var joiningAdmitted: Int?
    @ObservationIgnored private var askedAfterAdmission = false

    init(port: any CallPort, ownJID: @escaping @MainActor () -> JID?) {
        self.port = port
        self.ownJID = ownJID
    }

    /// Whether we have asked to join `room`'s call and wait for the answer.
    public func isWaiting(for room: BareJID) -> Bool {
        held.map { $0.call.room == room && ($0.phase == .asking || $0.phase == .waiting) } ?? false
    }

    /// No other call is in the way of one that let us in.
    public var canJoinAdmitted: Bool { !isBusy() }

    /// The account must stay connected: an answer or a join is still to come.
    public var needsConnection: Bool { held.map { $0.phase.isOpen || $0.phase == .admitted } ?? false }

    // MARK: What the person does

    /// Knocks again after nobody answered, or after the knock failed.
    public func askAgain() {
        guard let held else { return }
        switch held.phase {
        case .unanswered, .failed:
            askedAfterAdmission = false
            start(held.call)
        case .asking, .waiting, .joining, .admitted, .denied, .ended: return
        }
    }

    /// Joins a call that let us in while another one was going on.
    public func joinAdmitted() {
        guard let held, held.phase == .admitted, canJoinAdmitted else { return }
        enter(held.call)
    }

    /// Stops waiting, or dismisses how the wait ended.
    public func cancel() {
        guard let held else { return }
        move(to: nil)
        if held.phase.isOpen { takeBack(held.call.room) }
    }

    // MARK: What the call store tells

    /// A join was refused until a moderator lets us in: knock.
    func hold(_ call: HeldCall) {
        // Asking elsewhere takes back the earlier knock.
        if let held, held.phase.isOpen, held.call.room != call.room { takeBack(held.call.room) }
        askedAfterAdmission = joiningAdmitted != nil
        start(call)
    }

    /// Joining the call by any way ends the wait for it.
    func clear(for room: BareJID) {
        if held?.call.room == room { move(to: nil) }
    }

    /// We are leaving the room, and its call with it.
    func cancel(in room: BareJID) {
        if held?.call.room == room { cancel() }
    }

    /// Before the stream closes for good: nobody should let in somebody who left.
    func withdraw() async {
        guard let held, held.phase.isOpen else { return }
        move(to: nil)
        try? await port.withdrawKnock(in: held.call.room)
    }

    func clear() {
        move(to: nil)
        isStreamLost = false
    }

    func streamLost() {
        isStreamLost = true
        // Questions on that stream are void; the next one asks again.
        stopAsking()
    }

    func streamReady() {
        isStreamLost = false
        guard let held, held.phase.isOpen else { return }
        // A knock that the room never confirmed may not have reached it.
        ask(deadline == nil ? .knock : .look)
    }

    /// Takes a room's answer to our knock. True for every such notice, also
    /// a stale one, so that none of them opens a conversation.
    func receive(_ notice: CallServiceNotice) -> Bool {
        guard notice.code.hasPrefix("admission-") else { return false }
        guard !notice.isBroadcast, notice.to == ownJID(), let held, held.call.room == notice.from else { return true }
        switch (notice.code, held.phase) {
        case ("admission-granted", .asking), ("admission-granted", .waiting): admit(held.call)
        case ("admission-denied", .asking), ("admission-denied", .waiting): end(.denied(nil))
        case ("admission-unanswered", .asking), ("admission-unanswered", .waiting): end(.unanswered)
        case ("admission-call-ended", .denied), ("admission-call-ended", .unanswered), ("admission-call-ended", .failed): break
        case ("admission-call-ended", _): end(.ended)
        // The answer to the knock already says that we wait, and until when.
        default: break
        }
        return true
    }

    // MARK: The wait

    private func start(_ call: HeldCall) {
        move(to: Held(call: call, phase: .asking))
        ask(.knock)
    }

    private func move(to next: Held?) {
        stopAsking()
        deadline = nil
        if held != next { held = next }
    }

    private func end(_ phase: Phase) {
        guard let call = held?.call else { return }
        move(to: Held(call: call, phase: phase))
    }

    private func stopAsking() {
        generation += 1
        questions?.cancel()
        questions = nil
    }

    private func ask(_ question: Question) {
        stopAsking()
        // Without a stream, the next one asks.
        guard !isStreamLost, let room = held?.call.room else { return }
        let asked = generation
        questions = Task { [weak self] in await self?.follow(question, in: room, asked: asked) }
    }

    /// Asks until the room has decided or the wait is over.
    private func follow(_ first: Question, in room: BareJID, asked: Int) async {
        var question = first
        var attempt = 0
        while asked == generation {
            let pause: TimeInterval?
            do {
                let answer = try await self.answer(to: question, in: room, asked: asked)
                guard asked == generation else { return }
                pause = settle(answer)
                question = .look
                attempt = 0
            } catch {
                guard asked == generation else { return }
                pause = pauseAfter(error as? KnockRefusal ?? .unanswered, attempt: attempt)
                attempt += 1
            }
            guard let pause else { return }
            do { try await timing.sleep(pause) } catch { return }
        }
    }

    /// The answer goes to the device that knocked last, and this stream may
    /// be a new one: knocking while waiting only moves the wait here. A room
    /// that refuses to move it, as when the call is locked, still holds it.
    private func answer(to question: Question, in room: BareJID, asked: Int) async throws -> Answer {
        guard question == .look else { return .here(try await port.knock(in: room)) }
        let status = try await port.knockStatus(in: room)
        // Given up meanwhile: a knock now would be a new one.
        guard case .waiting(let until) = status, asked == generation else { return .here(status) }
        // Our own knock is over, so this one is another device's.
        if isLongOver { return .here(.none) }
        do {
            return .here(try await port.knock(in: room))
        } catch KnockRefusal.callEnded {
            throw KnockRefusal.callEnded
        } catch {
            return .elsewhere(until: until)
        }
    }

    /// How long until we look again; nil once the room has decided.
    private func settle(_ answer: Answer) -> TimeInterval? {
        switch answer {
        case .here(.waiting(let until)): return keepWaiting(until: until)
        case .elsewhere(let until): return min(keepWaiting(until: until), timing.lookAgain)
        case .here(.admitted):
            if askedAfterAdmission {
                end(.failed("We couldn’t join the call. Try again."))
            } else if let call = held?.call {
                admit(call)
            }
        case .here(.denied): end(.denied(nil))
        case .here(.expired): end(.unanswered)
        // Taken back on another device.
        case .here(.none): move(to: nil)
        }
        return nil
    }

    private func keepWaiting(until: Date) -> TimeInterval {
        askedAfterAdmission = false
        if held?.phase != .waiting { held?.phase = .waiting }
        // This clock may differ from the server's, so the wait is bounded by both.
        let now = timing.now()
        let left = min(max(until.timeIntervalSince(now), 0), timing.limit) + timing.answerGrace
        deadline = now.addingTimeInterval(left)
        return left
    }

    private func pauseAfter(_ refusal: KnockRefusal, attempt: Int) -> TimeInterval? {
        let retry = attempt < timing.retries.count ? timing.retries[attempt] : nil
        switch refusal {
        case .callEnded: end(.ended)
        case .deniedForCall: end(.denied("You can’t ask again during this call."))
        case .refused(let text): end(.failed(text ?? "You can’t join this call."))
        case .askedTooOften, .tooManyWaiting, .unanswered:
            if let deadline {
                // The room holds our wait, whatever this one question came to.
                if timing.now() < deadline { return retry ?? timing.lookAgain }
                end(.failed("We couldn’t find out whether you were let in. Try again."))
            } else if refusal == .askedTooOften {
                end(.failed("You’ve asked several times. Wait a few minutes, then try again."))
            } else if refusal == .tooManyWaiting {
                end(.failed("Too many people are waiting right now. Try again in a moment."))
            } else if let retry {
                // The room may still be loading, as after a server restart.
                return retry
            } else {
                end(.failed("We couldn’t ask to join. Try again."))
            }
        }
        return nil
    }

    /// The wait ran out a while ago, as when a laptop wakes up.
    private var isLongOver: Bool {
        deadline.map { timing.now() > $0.addingTimeInterval(timing.lookAgain) } ?? false
    }

    /// Straight into the call, unless another one is going on. Long after
    /// the wait, the person joins by hand.
    private func admit(_ call: HeldCall) {
        if isLongOver || isBusy() { end(.admitted) } else { enter(call) }
    }

    /// The join clears the wait once it has the call slot. One that never
    /// got that far leaves the offer to join by hand.
    private func enter(_ call: HeldCall) {
        stopAsking()
        held?.phase = .joining
        let entered = generation
        joiningAdmitted = entered
        Task { [weak self] in
            await self?.join(call) { [weak self] in self?.generation == entered }
            guard let self else { return }
            if joiningAdmitted == entered { joiningAdmitted = nil }
            if generation == entered { end(.admitted) }
        }
    }

    /// Best effort: a knock nobody takes back runs out by itself.
    private func takeBack(_ room: BareJID) {
        Task { [port] in try? await port.withdrawKnock(in: room) }
    }
}
