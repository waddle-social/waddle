import Observation

/// The device's one call line. Every account has its own call slot
/// (`CallStore`) on its own stream; the line lets one of them be live at a
/// time, as the web's single slot does, so the ringer, the system's call
/// screen and the dock have one call to follow whichever account is shown.
///
/// A slot asks the line wherever it would go live (a proposal, a call
/// placed, a room's call joined), synchronously on the main actor, so no
/// two slots are live at once and the line's account needs no arbitration.
/// First come, first served: nothing is taken from the call that has it.
@MainActor @Observable public final class CallLine {
    /// The line's call, for whoever shows it or rings for it.
    public struct Call: Equatable, Sendable {
        public let account: AccountKey
        public let state: CallState
    }

    private var slots: [AccountKey: CallStore] = [:]
    /// The account a call push waits on: it has the line until its call
    /// arrives, so the system's screen that already rings is not taken over.
    public private(set) var reservation: AccountKey?
    /// Whose call the line last had; its ending is still the line's to tell.
    private var last: AccountKey?

    public init() { /* a free line */ }

    /// Puts `calls` on the line as `key`'s slot, in place of any it had.
    public func connect(_ calls: CallStore, for key: AccountKey) {
        slots[key] = calls
        calls.lineIsBusy = { [weak self, weak calls] in
            guard let self, let calls, self.slots[key] === calls else { return false }
            return self.isBusy(for: key)
        }
        calls.onWentLive = { [weak self, weak calls] in
            guard let self, let calls, self.slots[key] === calls else { return }
            self.last = key
        }
        if calls.state.isLive { last = key }
    }

    /// Takes `calls` off the line. A session that has since been replaced
    /// leaves its successor on.
    public func disconnect(_ calls: CallStore, for key: AccountKey) {
        calls.lineIsBusy = { false }
        calls.onWentLive = nil
        guard slots[key] === calls else { return }
        slots[key] = nil
        if last == key { last = nil }
    }

    /// Keeps the line for `key` until its pushed call arrives; nil lets go.
    public func reserve(for key: AccountKey?) {
        if reservation != key { reservation = key }
    }

    /// The account whose slot is live.
    public var holder: AccountKey? {
        slots.first { $0.value.state.isLive }?.key
    }

    /// The slot of `key`'s account, while it is on the line.
    public func slot(for key: AccountKey) -> CallStore? { slots[key] }

    /// The call to ring for and show: the live one, else the ending of the
    /// one the line last had, until that is dismissed.
    public var call: Call? {
        if let holder, let state = slots[holder]?.state { return Call(account: holder, state: state) }
        guard let last, let state = slots[last]?.state, case .ended = state else { return nil }
        return Call(account: last, state: state)
    }

    /// Whether `key`'s slot must stay as it is: another account's call is
    /// live, or the line is kept for another account's pushed call.
    public func isBusy(for key: AccountKey) -> Bool {
        if let reservation, reservation != key { return true }
        return slots.contains { $0.key != key && $0.value.state.isLive }
    }

    /// Whether any account has a call ringing, being placed or on.
    public var isBusy: Bool { holder != nil }
}
