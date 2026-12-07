import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
private final class FakeSession {
    let name: String
    var isInCall = false
    init(_ name: String) { self.name = name }
}

/// Holds whoever waits on it until opened.
@MainActor
private final class Gate {
    private var isOpen = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func wait() async {
        if isOpen { return }
        await withCheckedContinuation { waiters.append($0) }
    }

    func open() {
        isOpen = true
        waiters.forEach { $0.resume() }
        waiters = []
    }
}

/// A device with accounts on it, and servers that answer restorations.
@MainActor
private final class Device {
    var registry = AccountRegistry()
    var answers: [AccountKey: AccountRestoration<FakeSession>] = [:]
    var restoreGates: [AccountKey: Gate] = [:]
    var stopGates: [String: Gate] = [:]
    /// What happened, in order: `restore a`, `start a`, `stop a`.
    var log: [String] = []
    var clock: TimeInterval = 100
    /// Accounts something outside is waiting on.
    var held: Set<AccountKey> = []
    private(set) var runtimes: AccountRuntimes<FakeSession>!

    init(cap: Int = 2) {
        runtimes = AccountRuntimes(
            cap: cap,
            hooks: .init(
                registry: { [unowned self] in registry },
                restore: { [unowned self] account in
                    log.append("restore \(account.tenant)")
                    await restoreGates[account.key]?.wait()
                    return answers[account.key] ?? .live(FakeSession(account.tenant))
                },
                started: { [unowned self] session, _ in log.append("start \(session.name)") },
                stop: { [unowned self] session in
                    await stopGates[session.name]?.wait()
                    log.append("stop \(session.name)")
                },
                needsSignIn: { [unowned self] key in registry.setNeedsSignIn(key, true) },
                isPinned: { $0.isInCall },
                held: { [unowned self] in held }
            ),
            now: { [unowned self] in
                clock += 1
                return date(clock)
            }
        )
    }

    @discardableResult
    func add(_ name: String) -> Account {
        let account = Account(origin: URL(string: "https://\(name)")!, jid: bare("me@\(name)"), addedAt: date(clock))
        clock += 1
        let shown = registry.activeKey
        registry.upsertAndSelect(account)
        if let shown { registry.select(shown) }
        return account
    }

    var live: Set<String> { Set(runtimes.sessions.values.map(\.name)) }

    /// Lets the work already started run until `entry` has happened.
    func reach(_ entry: String) async {
        for _ in 0..<1_000 where !log.contains(entry) { await Task.yield() }
    }
}

@MainActor
@Suite("Account runtimes")
struct AccountRuntimesTests {
    @Test func everyAccountOnTheDeviceGetsASession() async {
        let device = Device()
        let a = device.add("a")
        let b = device.add("b")
        await device.runtimes.sync()
        #expect(device.runtimes.sessions[a.key]?.name == "a")
        #expect(device.runtimes.sessions[b.key]?.name == "b")
        #expect(device.log.filter { $0.hasPrefix("start") }.sorted() == ["start a", "start b"])
    }

    @Test func accountsOverTheCapArePausedNotConnected() async {
        let device = Device(cap: 2)
        let a = device.add("a")
        let b = device.add("b")
        let c = device.add("c")
        await device.runtimes.sync()
        // `a` is shown; of the others the one added last was used last.
        #expect(device.live == ["a", "c"])
        #expect(device.runtimes.paused == [b.key])
        #expect(device.runtimes.sessions[a.key] != nil && device.runtimes.sessions[c.key] != nil)
    }

    @Test func showingAPausedAccountConnectsItAndPausesTheLeastRecentlyUsed() async {
        let device = Device(cap: 2)
        let a = device.add("a")
        let b = device.add("b")
        let c = device.add("c")
        await device.runtimes.sync()
        device.registry.select(b.key)
        await device.runtimes.sync()
        // `a` was shown since `c` was added, so `c` is the one used longest ago.
        #expect(device.live == ["a", "b"])
        #expect(device.runtimes.paused == [c.key])
        #expect(device.log.contains("stop c"))
        _ = a
    }

    @Test func showingALiveAccountNeitherRestoresNorStopsAnything() async {
        let device = Device(cap: 2)
        device.add("a")
        let b = device.add("b")
        await device.runtimes.sync()
        let before = device.log
        device.registry.select(b.key)
        await device.runtimes.sync()
        #expect(device.log == before)
    }

    @Test func anAccountWithACallOnIsNotPaused() async {
        let device = Device(cap: 2)
        let a = device.add("a")
        let b = device.add("b")
        let c = device.add("c")
        await device.runtimes.sync()
        device.registry.select(c.key)
        await device.runtimes.sync()
        // `c` is now the more recently used, so `a` would be the one paused.
        device.runtimes.sessions[a.key]?.isInCall = true
        device.registry.select(b.key)
        await device.runtimes.sync()
        #expect(device.live == ["a", "b"])
        #expect(device.runtimes.paused == [c.key])
    }

    /// A call push waits on a paused account: it is connected for as long
    /// as the push waits, in place of the least recently used.
    @Test func aHeldAccountIsConnectedOverTheCapAndPausedAgainWhenLetGo() async {
        let device = Device(cap: 2)
        let a = device.add("a")
        let b = device.add("b")
        let c = device.add("c")
        await device.runtimes.sync()
        #expect(device.runtimes.paused == [b.key])

        device.held = [b.key]
        await device.runtimes.sync()
        #expect(device.live == ["a", "b"])
        #expect(device.runtimes.paused == [c.key])

        device.held = []
        await device.runtimes.sync()
        #expect(device.live == ["a", "c"])
        #expect(device.runtimes.paused == [b.key])
        _ = a
    }

    /// Nothing is held for an account that cannot connect.
    @Test func holdingAnAccountThatMustSignInAgainConnectsNothing() async {
        let device = Device(cap: 2)
        device.add("a")
        let b = device.add("b")
        device.registry.setNeedsSignIn(b.key, true)
        device.held = [b.key]
        await device.runtimes.sync()
        #expect(device.live == ["a"])
    }

    @Test func aRefusedAccountIsMarkedAndItsPlaceGoesToAPausedOne() async {
        let device = Device(cap: 2)
        let a = device.add("a")
        let b = device.add("b")
        let c = device.add("c")
        device.answers[c.key] = .needsSignIn
        await device.runtimes.sync()
        #expect(device.registry[c.key]?.needsSignIn == true)
        #expect(device.live == ["a", "b"])
        #expect(device.runtimes.paused.isEmpty)
        _ = (a, b)
    }

    /// A registry that never records the refusal must not be asked forever.
    @Test func aRefusalIsRememberedEvenIfTheRegistryDoesNotRecordIt() async {
        let device = Device(cap: 2)
        let a = device.add("a")
        device.answers[a.key] = .needsSignIn
        await device.runtimes.sync()
        device.registry.setNeedsSignIn(a.key, false)
        await device.runtimes.sync()
        #expect(device.log == ["restore a"])
    }

    @Test func anAccountThatCouldNotBeAskedAboutIsAskedAgainOnTheNextSync() async {
        let device = Device()
        let a = device.add("a")
        device.answers[a.key] = .unavailable
        await device.runtimes.sync()
        #expect(device.runtimes.sessions.isEmpty)
        #expect(device.runtimes.unavailable == [a.key])
        #expect(device.registry[a.key]?.needsSignIn == false)

        device.answers[a.key] = nil
        await device.runtimes.sync()
        #expect(device.live == ["a"])
        #expect(device.runtimes.unavailable.isEmpty)
    }

    @Test func aRestorationThatFinishesAfterItsAccountWasRemovedIsStopped() async {
        let device = Device()
        let a = device.add("a")
        let gate = Gate()
        device.restoreGates[a.key] = gate
        let syncing = Task { await device.runtimes.sync() }
        await device.reach("restore a")
        device.registry.remove(a.key)
        let removing = Task {
            await device.runtimes.remove(a.key)
            device.log.append("removed a")
        }
        await Task.yield()
        #expect(!device.log.contains("removed a"))
        gate.open()
        await syncing.value
        await removing.value
        #expect(device.runtimes.sessions.isEmpty)
        #expect(device.log == ["restore a", "stop a", "removed a"])
    }

    /// The two would share the account's unsent messages and its resource.
    @Test func anAccountIsNotRestoredBeforeItsLastSessionHasStopped() async {
        let device = Device(cap: 1)
        let a = device.add("a")
        let b = device.add("b")
        await device.runtimes.sync()
        let gate = Gate()
        device.stopGates["a"] = gate
        device.log = []

        device.registry.select(b.key)
        let pausing = Task { await device.runtimes.sync() }
        await Task.yield()
        device.registry.select(a.key)
        let resuming = Task { await device.runtimes.sync() }
        await Task.yield()
        #expect(!device.log.contains("restore a"))

        gate.open()
        await pausing.value
        await resuming.value
        #expect(device.log.firstIndex(of: "stop a")! < device.log.firstIndex(of: "restore a")!)
        #expect(device.live == ["a"])
    }

    @Test func removingAPausedAccountWaitsForItsEarlierStop() async {
        let device = Device(cap: 1)
        let a = device.add("a")
        let b = device.add("b")
        await device.runtimes.sync()
        let gate = Gate()
        device.stopGates["a"] = gate
        device.log = []

        device.registry.select(b.key)
        device.runtimes.reconcile()
        await device.runtimes.sync(awaiting: b.key)
        #expect(device.live == ["b"])
        device.registry.remove(a.key)
        let removing = Task {
            await device.runtimes.remove(a.key)
            device.log.append("removed a")
        }
        await Task.yield()
        #expect(!device.log.contains("removed a"))
        gate.open()
        await removing.value
        await device.runtimes.sync()
        #expect(device.log == ["restore b", "start b", "stop a", "removed a"])
        #expect(device.live == ["b"])
    }

    @Test func signingInAgainReplacesTheLiveSessionAfterStoppingIt() async {
        let device = Device()
        let a = device.add("a")
        await device.runtimes.sync()
        device.log = []
        let fresh = FakeSession("a2")
        await device.runtimes.install(fresh, for: a)
        #expect(device.runtimes.sessions[a.key] === fresh)
        #expect(device.log == ["stop a", "start a2"])
    }

    @Test func signingInWhileTheAccountIsBeingRestoredKeepsOnlyTheNewSession() async {
        let device = Device()
        let a = device.add("a")
        let gate = Gate()
        device.restoreGates[a.key] = gate
        let syncing = Task { await device.runtimes.sync() }
        await device.reach("restore a")
        let fresh = FakeSession("a2")
        let installing = Task { await device.runtimes.install(fresh, for: a) }
        await Task.yield()
        gate.open()
        await syncing.value
        await installing.value
        #expect(device.runtimes.sessions[a.key] === fresh)
        #expect(device.log == ["restore a", "stop a", "start a2"])
    }

    @Test func removingAnAccountStopsItsSessionTheWayTheCallerAsks() async {
        let device = Device()
        let a = device.add("a")
        await device.runtimes.sync()
        device.log = []
        device.registry.remove(a.key)
        await device.runtimes.remove(a.key) { session in device.log.append("sign out \(session.name)") }
        #expect(device.runtimes.sessions.isEmpty)
        #expect(device.log == ["sign out a"])
    }

    @Test func removingABackgroundAccountKeepsTheShownSessionAndMakesRoomForAPausedAccount() async {
        let device = Device(cap: 2)
        let shown = device.add("shown")
        let paused = device.add("paused")
        let removed = device.add("removed")
        await device.runtimes.sync()
        let original = device.runtimes.sessions[shown.key]
        original?.isInCall = true
        #expect(device.runtimes.paused == [paused.key])

        device.registry.remove(removed.key)
        await device.runtimes.remove(removed.key) { session in
            device.log.append("sign out \(session.name)")
        }
        await device.runtimes.sync()

        #expect(device.registry.activeKey == shown.key)
        #expect(device.runtimes.sessions[shown.key] === original)
        #expect(original?.isInCall == true)
        #expect(device.runtimes.sessions[paused.key] != nil)
        #expect(device.runtimes.sessions[removed.key] == nil)
        #expect(device.log.contains("sign out removed"))
        #expect(!device.log.contains("stop shown"))
    }

    /// A call push for the shown account cannot wait on another account's
    /// unreachable server.
    @Test func waitingForOneAccountDoesNotWaitForAnother() async {
        let device = Device()
        let a = device.add("a")
        let b = device.add("b")
        let gate = Gate()
        device.restoreGates[b.key] = gate
        await device.runtimes.sync(awaiting: a.key)
        #expect(device.runtimes.sessions[a.key] != nil)
        #expect(device.runtimes.sessions[b.key] == nil)
        #expect(device.runtimes.restoring == [b.key])

        gate.open()
        await device.runtimes.sync()
        #expect(device.live == ["a", "b"])
        #expect(device.runtimes.restoring.isEmpty)
    }

    /// A sign-in waits for the account's last session to stop. Anything
    /// that looks at the accounts meanwhile must leave the new one alone.
    @Test func aSessionBeingInstalledSurvivesASyncThatRunsFirst() async {
        let device = Device()
        let a = device.add("a")
        await device.runtimes.sync()
        let gate = Gate()
        device.stopGates["a"] = gate
        device.log = []

        let fresh = FakeSession("a2")
        let installing = Task { await device.runtimes.install(fresh, for: a) }
        await Task.yield()
        device.runtimes.reconcile()
        gate.open()
        await installing.value
        await device.runtimes.sync()
        #expect(device.runtimes.sessions[a.key] === fresh)
        #expect(device.log == ["stop a", "start a2"])
    }
}
