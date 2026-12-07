import Foundation
import Observation
import WaddleKit
#if os(iOS)
import UIKit
#endif

/// The device's calls, whichever account they are on. Every session has
/// its own call slot; the device has one line (`CallLine`), and the call
/// that has it owns the ringer, on an iPhone or iPad the system's call
/// screen, and the dock. The shown account plays no part: a call on an
/// account that is not shown rings, is answered and runs like any other,
/// on its own session.
///
/// `AppState` tells it which sessions exist (`started`, `stopped`) and
/// hands it call pushes (`receive`); it reads `session` for the call to
/// show and `heldAccounts` for the accounts that must stay connected.
@MainActor
@Observable
final class DeviceCalls {
    struct Hooks {
        var accounts: @MainActor () -> AccountRegistry
        /// Brings an account's session up for a call push (see `PushedCalls.Hooks.slot`).
        var bringUp: @MainActor (AccountKey?) async -> PushedCalls.Slot
        /// The accounts call pushes wait on changed.
        var heldAccountsChanged: @MainActor () -> Void
        /// Shows the account a call was answered on. Only a phone asks, as
        /// Android does; a Mac and an iPad keep the shown account, as the web does.
        var show: @MainActor (AccountKey) async -> Void
    }

    let line = CallLine()
    private var sessions: [AccountKey: ActiveSession] = [:]
    @ObservationIgnored private let hooks: Hooks
    @ObservationIgnored private let ringer: CallRinger
    @ObservationIgnored private var selfMute: (marker: SelfMuteMarker.Marker, task: Task<Void, Never>)?
    /// The call seen ringing here, and whether its account was shown when
    /// it was answered.
    @ObservationIgnored private var rang: (sid: String, wasShown: Bool)?
    #if os(iOS)
    @ObservationIgnored private lazy var systemCalls = makeSystemCalls()
    @ObservationIgnored private lazy var pushed = PushedCalls(hooks: .init(
        owner: { [weak self] in self?.owner(of: $0) },
        slot: { [weak self] in await self?.hooks.bringUp($0) ?? .gone },
        current: { [weak self] in self?.sessions[$0]?.coordinator.calls },
        expire: { [weak self] sid, cancellingAnswer in
            self?.systemCalls.pushExpired(sid: sid, cancellingAnswer: cancellingAnswer) ?? false
        },
        waitingChanged: { [weak self] in self?.waitingChanged() }
    ))
    #endif

    init(notifications: NotificationController, hooks: Hooks) {
        self.hooks = hooks
        ringer = CallRinger(notifications: notifications)
        if !AppState.isHostingTests { follow() }
    }

    /// The session whose call has the line, or had it and still shows how
    /// it ended.
    var session: ActiveSession? {
        line.call.flatMap { sessions[$0.account] }
    }

    /// Whether any account has a call ringing, being placed or on.
    var isBusy: Bool { line.isBusy }

    /// Accounts that must stay connected although they have no call yet:
    /// a call push waits on them.
    var heldAccounts: Set<AccountKey> {
        #if os(iOS)
        Set(pushed.waiting)
        #else
        []
        #endif
    }

    /// `active` has become its account's session.
    func started(_ active: ActiveSession) {
        let key = active.account.key
        sessions[key] = active
        line.connect(active.coordinator.calls, for: key)
        #if os(iOS)
        pushed.started(active.coordinator.calls, for: key)
        #endif
    }

    /// `active` is over, its call with it. Called once it has stopped: the
    /// line is not free while its media may still be up.
    func stopped(_ active: ActiveSession) {
        let key = active.account.key
        line.disconnect(active.coordinator.calls, for: key)
        guard sessions[key] === active else { return }
        sessions[key] = nil
        #if os(iOS)
        // A pushed call cannot outlive its account. One whose session is
        // only being replaced or restored keeps waiting for the next.
        if hooks.accounts()[key]?.needsSignIn != false { pushed.forget(key) }
        #endif
    }

    /// An account was removed even if it never got a session. End a call
    /// push still waiting for it instead of reserving the line until timeout.
    func forget(_ key: AccountKey) {
        #if os(iOS)
        pushed.forget(key)
        #endif
    }

    /// Another account is on screen. The call stays where it is; on a
    /// phone its stage, which covered the account that was shown, goes
    /// back to the dock.
    func shownAccountChanged() {
        if let active = session, let sid = active.coordinator.calls.state.sid {
            active.callStage.update(sid) { $0.minimise() }
        }
        // Who tells a room about our microphone depends on who is shown.
        apply(read())
    }

    // MARK: - Following the line

    private struct Snapshot {
        var call: CallLine.Call?
        var isDoNotDisturb = false
        var isMediaConnected = false
        var isMuted = false
        var selfMute: SelfMuteMarker.Marker?
    }

    /// Keeps the ringer, the system's call screen and a room's mute marker
    /// in step with the line's call. One observer for the device: when a
    /// call ends on one account and another's begins, both are seen in
    /// order, and the ending is told with its reason.
    private func follow() {
        let snapshot = withObservationTracking {
            read()
        } onChange: { [weak self] in
            Task { @MainActor in self?.follow() }
        }
        apply(snapshot)
    }

    private func read() -> Snapshot {
        // Every slot, not only the line's: a pushed call is adopted by its
        // own account's slot.
        for active in sessions.values { _ = active.coordinator.calls.state }
        var snapshot = Snapshot(call: line.call)
        #if os(iOS)
        // The directory can name a pushed call while it still waits.
        for key in pushed.waiting { _ = sessions[key]?.coordinator.directory.channels }
        #endif
        guard let active = session else { return snapshot }
        let coordinator = active.coordinator
        snapshot.isDoNotDisturb = coordinator.status.availability == .doNotDisturb
        snapshot.isMediaConnected = active.callMedia.phase == .connected
        snapshot.isMuted = active.callMedia.isMicrophoneMutedByChoice
        snapshot.selfMute = SelfMuteMarker.marker(
            calls: coordinator.calls, media: active.callMedia, isOnline: coordinator.connection == .online)
        // The directory can name a call after it was first reported.
        _ = coordinator.directory.channels
        return snapshot
    }

    private func apply(_ snapshot: Snapshot) {
        let active = session
        let state = snapshot.call?.state ?? .idle
        #if os(iOS)
        // A proposal and its end can both arrive before this runs. A
        // finished invitation must not keep the pre-session screen ringing.
        for (key, session) in sessions { pushed.slotChanged(session.coordinator.calls, for: key) }
        systemCalls.update(
            state: state, isMediaConnected: snapshot.isMediaConnected, isMuted: snapshot.isMuted,
            isDoNotDisturb: snapshot.isDoNotDisturb)
        systemCalls.refreshName()
        #endif
        ringer.show(CallAlert(state: state, isDoNotDisturb: snapshot.isDoNotDisturb).flatMap { alert in
            guard let active else { return nil }
            var callerName = ""
            if case .ring(let ring) = alert { callerName = active.coordinator.directory.title(for: .direct(ring.from)) }
            return .init(alert: alert, account: active.account, callerName: callerName)
        })
        advertiseSelfMute(snapshot.selfMute, for: active)
        showAnsweredCall(snapshot.call)
    }

    /// A room hears whether our microphone is on from the session's own
    /// shell (`advertisingSelfMute`); the shell of an account that is not
    /// shown is not there to tell it.
    private func advertiseSelfMute(_ marker: SelfMuteMarker.Marker?, for active: ActiveSession?) {
        var wanted = marker
        if let active, active.account.key == hooks.accounts().activeKey { wanted = nil }
        guard wanted != selfMute?.marker else { return }
        selfMute?.task.cancel()
        selfMute = nil
        guard let wanted, let active else { return }
        let calls = active.coordinator.calls
        let media = active.callMedia
        selfMute = (wanted, Task { await SelfMuteMarker.advertise(wanted, calls: calls, media: media) })
    }

    /// On a phone an answered call brings its account on screen, where its
    /// stage can cover it.
    private func showAnsweredCall(_ call: CallLine.Call?) {
        #if os(iOS)
        guard UIDevice.current.userInterfaceIdiom == .phone, let call, let sid = call.state.sid else { return }
        switch call.state {
        case .incoming(let incoming) where !incoming.isAccepting:
            if rang?.sid != sid { rang = (sid, false) }
            return
        case .incoming, .active: break
        case .idle, .outgoing, .joiningGroup, .inGroup, .ended: return
        }
        // Only the call that rang and was just answered: not one placed
        // from here, nor a session the other side replaced, which the
        // person may have left for another account since.
        guard let rang, rang.sid == sid, !rang.wasShown else { return }
        self.rang = (sid, true)
        guard call.account != hooks.accounts().activeKey else { return }
        Task { await hooks.show(call.account) }
        #endif
    }

    // MARK: - The system's call screen

    #if os(iOS)
    /// A VoIP push: reported to the system before anything else, also on a
    /// launch without a scene. A call nobody on this device can answer (no
    /// one account owns its push node, or the account must sign in again)
    /// is reported and ended in the same turn.
    func receive(_ push: CallPush?, callerName: String, completion: @escaping @MainActor () -> Void) {
        let registry = hooks.accounts()
        var isAnswerable = true
        var name = callerName
        if let push {
            if let account = owner(of: push).flatMap({ registry[$0] }) {
                isAnswerable = !account.needsSignIn
                name = Self.name(callerName, on: account, in: registry)
            } else {
                // An install from before accounts registers its account
                // only once its session is restored.
                isAnswerable = registry.isEmpty
            }
        }
        let verdict = systemCalls.receive(push, callerName: name, isAnswerable: isAnswerable, completion: completion)
        guard verdict == .awaiting, let push else { return }
        pushed.received(push)
    }

    /// With several accounts, the system's screen says which one is called.
    private static func name(_ caller: String, on account: Account, in registry: AccountRegistry) -> String {
        registry.accounts.count > 1 ? "\(caller) · \(account.tenant)" : caller
    }

    private func owner(of push: CallPush) -> AccountKey? {
        guard let owner = PushRegistrationStore.account(forNode: push.node) else { return nil }
        return hooks.accounts().resolve(.origin(owner.server, owner.account))?.key
    }

    /// The first account a push waits on has the line until its call
    /// arrives, and every such account stays connected.
    private func waitingChanged() {
        line.reserve(for: pushed.waiting.first)
        hooks.heldAccountsChanged()
    }

    /// The session of the call `sid`: the slot that holds it, else the
    /// account its push waits on.
    private func session(for sid: String) -> ActiveSession? {
        sessions.values.first { $0.coordinator.calls.state.sid == sid }
            ?? pushed.account(for: sid).flatMap { sessions[$0] }
    }

    /// The system may act before there is a signed-in session.
    private func makeSystemCalls() -> SystemCallCenter {
        let center = SystemCallCenter()
        center.handlers = .init(
            answer: { [weak self] sid in
                guard let active = self?.session(for: sid), active.coordinator.connection == .online else { return false }
                return await active.coordinator.calls.answer(sid: sid)
            },
            end: { [weak self] sid in await self?.session(for: sid)?.coordinator.calls.end(sid: sid) },
            finish: { [weak self] sid, decline in
                guard let self else { return }
                let active = self.session(for: sid)
                if !self.pushed.ended(sid: sid, declined: decline) { active?.coordinator.calls.markFinished(sid: sid) }
            },
            expirePush: { [weak self] sid in self?.pushed.expire(sid: sid) },
            setMuted: { [weak self] sid, isMuted in
                guard let active = self?.session(for: sid), active.coordinator.calls.state.sid == sid else { return }
                await active.callMedia.setMicrophone(!isMuted)
            },
            isReady: { [weak self] sid in
                guard let active = self?.session(for: sid) else { return false }
                let calls = active.coordinator.calls
                return active.coordinator.connection == .online && calls.state.sid == sid && calls.state.isLive
            },
            state: { [weak self] in self?.line.call?.state ?? .idle },
            isFinished: { [weak self] sid in
                guard let self else { return false }
                return self.pushed.isFinished(sid: sid)
                    || self.sessions.values.contains { $0.coordinator.calls.isFinished(sid: sid) }
            },
            name: { [weak self] call in
                // By the call's own account, which need not be the line's:
                // a push can wait while another account's ended call shows.
                guard let self else { return DirectoryStore().title(for: call.conversation) }
                let registry = self.hooks.accounts()
                let active = self.session(for: call.sid)
                let title = (active?.coordinator.directory ?? DirectoryStore()).title(for: call.conversation)
                guard let account = active?.account ?? self.pushed.account(for: call.sid).flatMap({ registry[$0] }) else {
                    return title
                }
                return Self.name(title, on: account, in: registry)
            }
        )
        return center
    }
    #endif
}
