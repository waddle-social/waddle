import Foundation
import Observation

/// What restoring an account's session came to.
public enum AccountRestoration<Session> {
    case live(Session)
    /// The server refused the stored credential, or there is none.
    case needsSignIn
    /// Nothing is known yet (offline, the keychain is locked): ask again.
    case unavailable
}

/// One session per account on this device (the web's `createAccountRuntimes`,
/// Android's `AppGraph` runtimes): the accounts `LiveAccountPlan` keeps live
/// each have one, whichever is shown.
@MainActor
@Observable
public final class AccountRuntimes<Session: AnyObject> {
    public struct Hooks {
        /// The accounts on the device now, and which is shown.
        public var registry: @MainActor () -> AccountRegistry
        public var restore: @MainActor (Account) async -> AccountRestoration<Session>
        public var started: @MainActor (Session, Account) -> Void
        public var stop: @MainActor (Session) async -> Void
        public var needsSignIn: @MainActor (AccountKey) -> Void
        public var isPinned: @MainActor (Session) -> Bool
        /// Accounts that must be live although they have no session to pin
        /// yet: a call push waits on them. Asked at every `reconcile()`.
        public var held: @MainActor () -> Set<AccountKey>

        public init(
            registry: @escaping @MainActor () -> AccountRegistry,
            restore: @escaping @MainActor (Account) async -> AccountRestoration<Session>,
            started: @escaping @MainActor (Session, Account) -> Void,
            stop: @escaping @MainActor (Session) async -> Void,
            needsSignIn: @escaping @MainActor (AccountKey) -> Void,
            isPinned: @escaping @MainActor (Session) -> Bool,
            held: @escaping @MainActor () -> Set<AccountKey> = { [] }
        ) {
            self.registry = registry
            self.restore = restore
            self.started = started
            self.stop = stop
            self.needsSignIn = needsSignIn
            self.isPinned = isPinned
            self.held = held
        }
    }

    public private(set) var sessions: [AccountKey: Session] = [:]
    /// Signed in but over the cap: no session until shown.
    public private(set) var paused: Set<AccountKey> = []
    /// Accounts whose restoration could not be answered; `sync()` asks again.
    public private(set) var unavailable: Set<AccountKey> = []
    /// Accounts whose session is on its way: being restored, or signed in
    /// and waiting for the last session to stop.
    public private(set) var restoring: Set<AccountKey> = []

    @ObservationIgnored private let cap: Int
    @ObservationIgnored private let hooks: Hooks
    @ObservationIgnored private let now: @MainActor () -> Date
    @ObservationIgnored private var lastUsed: [AccountKey: Date] = [:]
    @ObservationIgnored private var lastShown: AccountKey?
    /// Refused since the registry last heard of it, so a registry that has
    /// not recorded the refusal yet cannot ask for the same answer forever.
    @ObservationIgnored private var refused: Set<AccountKey> = []
    /// Bumped whenever what an account should have changes: a restoration
    /// that finishes under an older number is thrown away.
    @ObservationIgnored private var generation: [AccountKey: Int] = [:]
    /// Per account, everything that starts or stops its session runs one
    /// after another: two sessions of one account would share its unsent
    /// messages and its XMPP resource.
    @ObservationIgnored private var chains: [AccountKey: Task<Void, Never>] = [:]
    @ObservationIgnored private var enqueued = 0

    public init(cap: Int = LiveAccountPlan.cap, hooks: Hooks, now: @escaping @MainActor () -> Date = { .now }) {
        self.cap = cap
        self.hooks = hooks
        self.now = now
    }

    /// Brings the sessions in line with the registry and returns once
    /// nothing is starting or stopping: accounts the plan keeps live are
    /// restored, the others' sessions stopped. Safe to call at any time.
    public func sync() async {
        reconcile()
        await settle()
    }

    /// As `sync()`, returning as soon as `key`'s account has settled: the
    /// others carry on in the background.
    public func sync(awaiting key: AccountKey) async {
        reconcile()
        var seen: Task<Void, Never>?
        while let task = chains[key], task != seen {
            seen = task
            await task.value
        }
    }

    /// A sign-in produced `session`: it replaces whatever the account had.
    public func install(_ session: Session, for account: Account) async {
        let key = account.key
        let mine = fence(key)
        refused.remove(key)
        unavailable.remove(key)
        lastUsed[key] = now()
        if let old = sessions.removeValue(forKey: key) {
            enqueue(key) { [hooks] in await hooks.stop(old) }
        }
        // Spoken for until it is in place: a sync meanwhile restores nothing.
        restoring.insert(key)
        await enqueue(key) { [self] in
            guard generation[key] == mine else {
                await hooks.stop(session)
                return
            }
            restoring.remove(key)
            sessions[key] = session
            hooks.started(session, account)
        }.value
        // Its place among the live accounts may pause another.
        reconcile()
    }

    /// Ends the account's session, with `stop` in place of the usual stop
    /// (a sign-out does more). The caller takes the account off the registry.
    /// Even with no session to stop, wait for an earlier restore or stop:
    /// it may still be using the account's persistent outbox.
    public func remove(_ key: AccountKey, stop: (@MainActor (Session) async -> Void)? = nil) async {
        fence(key)
        refused.remove(key)
        unavailable.remove(key)
        lastUsed[key] = nil
        if let session = sessions.removeValue(forKey: key) {
            await enqueue(key) { [hooks] in await (stop ?? hooks.stop)(session) }.value
        } else {
            await chains[key]?.value
        }
    }

    /// As `sync()`, without waiting for what it starts: one account's slow
    /// server never holds up whoever asked.
    public func reconcile() {
        let registry = hooks.registry()
        if registry.activeKey != lastShown {
            lastShown = registry.activeKey
            if let shown = registry.activeKey { lastUsed[shown] = now() }
        }
        let known = Set(registry.accounts.map(\.key))
        refused.formIntersection(known)
        let accounts = registry.accounts.map { account in
            var account = account
            if refused.contains(account.key) { account.needsSignIn = true }
            return account
        }
        let plan = LiveAccountPlan(
            accounts: accounts, shown: registry.activeKey,
            pinned: Set(sessions.filter { hooks.isPinned($0.value) }.keys).union(hooks.held()),
            lastUsed: lastUsed, cap: cap)
        if paused != plan.paused { paused = plan.paused }
        unavailable.formIntersection(plan.live)

        for (key, session) in sessions where !plan.live.contains(key) {
            fence(key)
            sessions[key] = nil
            enqueue(key) { [hooks] in await hooks.stop(session) }
        }
        for key in restoring where !plan.live.contains(key) { fence(key) }
        for account in accounts where plan.live.contains(account.key) {
            let key = account.key
            guard sessions[key] == nil, !restoring.contains(key) else { continue }
            let mine = fence(key)
            restoring.insert(key)
            enqueue(key) { [self] in await restore(account, generation: mine) }
        }
    }

    private func restore(_ account: Account, generation mine: Int) async {
        let key = account.key
        guard generation[key] == mine else { return }
        let result = await hooks.restore(account)
        guard generation[key] == mine else {
            if case let .live(session) = result { await hooks.stop(session) }
            return
        }
        restoring.remove(key)
        switch result {
        case let .live(session):
            unavailable.remove(key)
            sessions[key] = session
            hooks.started(session, account)
        case .needsSignIn:
            unavailable.remove(key)
            refused.insert(key)
            hooks.needsSignIn(key)
            // Its place goes to a paused account.
            reconcile()
        case .unavailable:
            unavailable.insert(key)
        }
    }

    /// Makes anything in flight for `key` stale.
    @discardableResult
    private func fence(_ key: AccountKey) -> Int {
        restoring.remove(key)
        generation[key, default: 0] += 1
        return generation[key, default: 0]
    }

    @discardableResult
    private func enqueue(_ key: AccountKey, _ work: @escaping @MainActor () async -> Void) -> Task<Void, Never> {
        let previous = chains[key]
        enqueued += 1
        let task = Task { @MainActor in
            await previous?.value
            await work()
        }
        chains[key] = task
        return task
    }

    private func settle() async {
        var seen = -1
        while seen != enqueued {
            seen = enqueued
            for task in Array(chains.values) { await task.value }
        }
    }
}
