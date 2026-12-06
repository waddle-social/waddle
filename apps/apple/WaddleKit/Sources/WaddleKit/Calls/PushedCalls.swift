import Foundation

/// Call pushes whose call has not reached a slot yet. The system's screen
/// already rings for each (a VoIP push must be reported the moment it
/// arrives); this finds the account the push was sent to, has its session
/// brought up, and waits for the stream proposal to fill that account's
/// slot. Until then it remembers what the person did on the system's
/// screen (declined, ended) for the session to carry out.
///
/// Push metadata never becomes protocol state: only the proposal fills the
/// slot. The push's deadline bounds the wait, not the call.
@MainActor public final class PushedCalls {
    /// What bringing an account's session up came to.
    public enum Slot {
        case ready(CallStore)
        /// Not yet (offline, the keychain is locked): ask again.
        case unavailable
        /// Never: no such account, or it must sign in again.
        case gone
    }

    public struct Hooks {
        /// The account the push was sent to; nil unless exactly one is
        /// known to own its push node.
        public var owner: @MainActor (CallPush) -> AccountKey?
        /// Brings the account's session up and wakes its connection. Asked
        /// with nil while no owner is known: `.unavailable` if one may yet
        /// appear (an install from before accounts being restored).
        public var slot: @MainActor (AccountKey?) async -> Slot
        /// The account's slot now, if it has a session.
        public var current: @MainActor (AccountKey) -> CallStore?
        /// Takes the pushed call off the system's screen, failing an answer
        /// given there if `cancellingAnswer`. True while such an answer
        /// still waits for the call.
        public var expire: @MainActor (_ sid: String, _ cancellingAnswer: Bool) -> Bool
        /// `waiting` changed.
        public var waitingChanged: @MainActor () -> Void

        public init(
            owner: @escaping @MainActor (CallPush) -> AccountKey?,
            slot: @escaping @MainActor (AccountKey?) async -> Slot,
            current: @escaping @MainActor (AccountKey) -> CallStore?,
            expire: @escaping @MainActor (_ sid: String, _ cancellingAnswer: Bool) -> Bool,
            waitingChanged: @escaping @MainActor () -> Void
        ) {
            self.owner = owner
            self.slot = slot
            self.current = current
            self.expire = expire
            self.waitingChanged = waitingChanged
        }
    }

    private struct Waiting {
        let push: CallPush
        var owner: AccountKey?
        var deadline: Task<Void, Never>?
    }

    private let hooks: Hooks
    private let retry: Duration
    private var pending: [Waiting] = [] {
        didSet {
            if oldValue.map(\.owner) != pending.map(\.owner) { hooks.waitingChanged() }
        }
    }
    /// Ended on the system's screen before their account had a session.
    private var finished: [CallPush] = []
    private var declines: [CallPush] = []

    /// - Parameter retry: the first wait before asking again for a session
    ///   that is not available yet; it doubles up to four times this.
    public init(hooks: Hooks, retry: Duration = .milliseconds(500)) {
        self.hooks = hooks
        self.retry = retry
    }

    /// The accounts pushes wait on, first come first: they must stay
    /// connected, and the first has the device's line until its call arrives.
    public var waiting: [AccountKey] {
        var seen = Set<AccountKey>()
        return pending.compactMap(\.owner).filter { seen.insert($0).inserted }
    }

    /// The account the waiting push for `sid` was sent to.
    public func account(for sid: String) -> AccountKey? {
        pending.first { $0.push.sid == sid }?.owner
    }

    /// Whether the pushed call `sid` was ended on the system's screen.
    public func isFinished(sid: String) -> Bool {
        finished.contains { $0.sid == sid }
    }

    /// The system's screen rings for `push`: wait for its call.
    public func received(_ push: CallPush) {
        guard !pending.contains(where: { $0.push.sid == push.sid }) else { return }
        // The clock starts before restoration: authentication can take
        // longer than the invitation has left to ring.
        let deadline = Task { [weak self] in
            do {
                while !push.isExpired(at: .now) {
                    try await Task.sleep(for: .seconds(min(60, max(0, push.expires.timeIntervalSinceNow))))
                }
            } catch { return }
            self?.expire(push)
        }
        pending.append(Waiting(push: push, owner: hooks.owner(push), deadline: deadline))
        Task { [weak self] in await self?.bringUp(push) }
    }

    private func bringUp(_ push: CallPush) async {
        var backoff = retry
        while isPending(push) {
            guard !push.isExpired(at: .now) else { return expire(push) }
            let key = resolveOwner(of: push)
            switch await hooks.slot(key) {
            case .gone:
                // Nobody can answer it: an answer already given fails too.
                return expire(push, cancellingAnswer: true)
            case .unavailable:
                // Offline restoration and a keychain locked before first
                // unlock are temporary; neither means the call is over.
                guard isPending(push) else { return }
                do {
                    try await Task.sleep(for: min(backoff, .seconds(max(0, push.expires.timeIntervalSinceNow))))
                } catch { return expire(push) }
                backoff = min(backoff * 2, retry * 4)
            case .ready(let calls):
                guard isPending(push), let key else { return }
                guard !push.isExpired(at: .now) else { return expire(push) }
                carry(to: calls, for: key)
                // Over already, or the slot or the line is another call's:
                // the later proposal is left to the slot's busy handling.
                if calls.isFinished(sid: push.sid) || calls.isLineBusy
                    || (calls.state.isLive && calls.state.sid != push.sid) {
                    return expire(push)
                }
                // The system's screen waits for the stream proposal now.
                return
            }
        }
    }

    /// `key`'s account has a session: what was done on the system's screen
    /// before it had one is carried out.
    public func started(_ calls: CallStore, for key: AccountKey) {
        carry(to: calls, for: key)
    }

    private func carry(to calls: CallStore, for key: AccountKey) {
        for push in finished where hooks.owner(push) == key { calls.markFinished(sid: push.sid) }
        for push in declines where hooks.owner(push) == key {
            _ = calls.declinePushedCall(sid: push.sid)
            declines.removeAll { $0 == push }
        }
    }

    /// `key`'s slot changed. A waiting push whose call is in it now is
    /// adopted: the slot owns the call from here. One the stream says is
    /// over leaves the system's screen, with any answer given there.
    public func slotChanged(_ calls: CallStore, for key: AccountKey) {
        for waiting in pending where resolveOwner(of: waiting.push) == key {
            let sid = waiting.push.sid
            if calls.state.isLive, calls.state.sid == sid {
                remove(waiting.push)
            } else if calls.isFinished(sid: sid) {
                expire(waiting.push, cancellingAnswer: true)
            }
        }
    }

    /// The pushed call `sid` was ended on the system's screen, `declined`
    /// if by the person before it reached a slot. False when no push waits
    /// for `sid`: the call is its slot's by now.
    @discardableResult
    public func ended(sid: String, declined: Bool) -> Bool {
        guard let waiting = pending.first(where: { $0.push.sid == sid }) else { return false }
        let push = waiting.push
        let owner = resolveOwner(of: push)
        remove(push)
        if !finished.contains(push) {
            finished.append(push)
            if finished.count > 32 { finished.removeFirst() }
        }
        let calls = owner.flatMap(hooks.current)
        calls?.markFinished(sid: sid)
        guard declined else { return true }
        if let calls {
            _ = calls.declinePushedCall(sid: sid)
        } else {
            // An early decline waits for the session, which waits for the
            // proposal: only that can address the reject.
            declines.append(push)
            if declines.count > 32 { declines.removeFirst() }
        }
        return true
    }

    /// The wait for `sid` is over without an answer (its deadline, a
    /// failed answer, the system dropping its calls).
    public func expire(sid: String) {
        guard let waiting = pending.first(where: { $0.push.sid == sid }) else { return }
        expire(waiting.push)
    }

    /// `key`'s account is gone from the device or must sign in again:
    /// nothing can answer the pushes that wait on it.
    public func forget(_ key: AccountKey) {
        for waiting in pending where waiting.owner == key {
            expire(waiting.push, cancellingAnswer: true)
        }
    }

    private func expire(_ push: CallPush, cancellingAnswer: Bool = false) {
        guard isPending(push) else { return }
        // Once adopted, the slot owns the call's unanswered timer.
        if let calls = resolveOwner(of: push).flatMap(hooks.current), calls.state.isLive, calls.state.sid == push.sid {
            return remove(push)
        }
        // The deadline ends this wait and its system screen, not the
        // stream proposal's own ring window: a later proposal still rings.
        // An answer given on the system's screen has its own deadline, and
        // the push is kept until it settles so it can still be declined.
        if hooks.expire(push.sid, cancellingAnswer) {
            guard let index = pending.firstIndex(where: { $0.push == push }) else { return }
            pending[index].deadline?.cancel()
            pending[index].deadline = nil
        } else {
            remove(push)
        }
    }

    private func isPending(_ push: CallPush) -> Bool {
        pending.contains { $0.push == push }
    }

    /// The owner may only be known once its account is restored.
    private func resolveOwner(of push: CallPush) -> AccountKey? {
        guard let index = pending.firstIndex(where: { $0.push == push }) else { return hooks.owner(push) }
        if pending[index].owner == nil, let owner = hooks.owner(push) { pending[index].owner = owner }
        return pending[index].owner
    }

    private func remove(_ push: CallPush) {
        guard let index = pending.firstIndex(where: { $0.push == push }) else { return }
        pending[index].deadline?.cancel()
        pending.remove(at: index)
    }
}
