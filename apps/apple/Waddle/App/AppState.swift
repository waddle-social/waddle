import Foundation
import Observation
import WaddleKit

/// App-wide state: the accounts on this device, which one is shown,
/// whether it is signed in, and the sessions. Every account the live plan
/// keeps connected has one; a paused account keeps its credential, unsent
/// messages and push registrations until it is shown.
@MainActor
@Observable
final class AppState {
    static let shared = AppState()
    static let isHostingTests = ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil

    enum PushRegistrationStatus: Equatable {
        case waiting
        case registering
        case registered
        case failed(String)

        var title: String {
            switch self {
            case .waiting: return "Waiting for device token"
            case .registering: return "Registering device"
            case .registered: return "Device registered"
            case .failed: return "Needs attention"
            }
        }
    }

    enum Phase: Equatable {
        case launching
        case signedOut
        /// Waiting for the user to approve the device code in a browser.
        case authorizing(DeviceAuthorization)
        case signedIn
    }

    private(set) var phase: Phase = .launching
    /// The server the sign-in screen is on. Never where a live account's
    /// requests go: those use the account's own origin.
    private(set) var server: URL
    /// Every account on this device, and which one is shown.
    private(set) var accounts: AccountRegistry {
        didSet {
            if accounts != oldValue { ServerSettings.save(accounts) }
        }
    }
    /// Signing in to one more account: sign-in is offered over the shell,
    /// with Cancel, and every session keeps running behind it.
    private(set) var isAddingAccount = false
    private(set) var providers: [AuthProvider] = []
    private(set) var isLoadingProviders = false
    var errorMessage: String?
    private var pushRegistrationStatuses: [AccountKey: PushRegistrationStatus] = [:]
    /// An account being removed cannot start another restoration, sign-in
    /// or notification action. Also drives the sign-out controls.
    private(set) var signingOutAccounts: Set<AccountKey> = []
    private(set) var notificationPermission: NotificationControl.Permission = .undetermined
    /// One session per account the live plan keeps connected.
    @ObservationIgnored private(set) var runtimes: AccountRuntimes<ActiveSession>!
    @ObservationIgnored var finishPendingPushRegistration: (@MainActor (SessionCoordinator) async -> Void)?

    /// An account came online: its push registrations are made or renewed.
    @ObservationIgnored var restartPushRegistration: (@MainActor (AccountKey) -> Void)?
    @ObservationIgnored var setVoIPPushEnabled: (@MainActor (Bool) -> Void)?

    let notifications: NotificationController
    @ObservationIgnored private let userInput = UserInputMonitor()
    @ObservationIgnored private let pdfAttachments = PDFAttachmentStore.shared
    /// The device's calls, whichever account they are on: the one line,
    /// the ringer and the system's call screen.
    @ObservationIgnored private(set) lazy var calls = DeviceCalls(
        notifications: notifications,
        hooks: .init(
            accounts: { [weak self] in self?.accounts ?? AccountRegistry() },
            bringUp: { [weak self] key in await self?.callSlot(for: key) ?? .gone },
            heldAccountsChanged: { [weak self] in self?.runtimes.reconcile() },
            show: { [weak self] key in await self?.showAnsweredCall(on: key) }
        ))
    let preferences: Preferences

    @ObservationIgnored private let restorer: AccountSessionRestorer
    @ObservationIgnored private var pollTask: Task<Void, Never>?
    @ObservationIgnored private var isBootstrapping = false
    @ObservationIgnored private var hasBootstrapped = false
    @ObservationIgnored private var legacyRestoreTask: Task<Void, Never>?
    @ObservationIgnored private var retryTask: Task<Void, Never>?
    @ObservationIgnored private var appActivityUpdate: Task<Void, Never>?
    /// Bumped whenever the shown account or the sign-in in progress changes.
    @ObservationIgnored private var sessionGeneration = 0
    @ObservationIgnored private var pendingNotificationActions: [(owner: AccountTarget, action: NotificationAction)] = []
    /// The sign-in flow's client, for `server`.
    @ObservationIgnored private var client: AuthClient
    /// The server `providers` were loaded from.
    @ObservationIgnored private var providersServer: URL?

    /// A meeting link waiting to be shown (`MeetingLinkIntake`).
    var openedMeeting: MeetingLink?

    /// The shown account's session, once it has one.
    var session: ActiveSession? {
        accounts.activeKey.flatMap { runtimes.sessions[$0] }
    }

    /// Every account as a switcher shows it.
    var accountTiles: [AccountTile] {
        AccountTile.tiles(in: accounts) { key in
            let coordinator = coordinator(for: key)
            return .init(
                connection: coordinator?.connection, isRestoring: runtimes.restoring.contains(key),
                isPaused: runtimes.paused.contains(key), unread: coordinator?.unread.total ?? 0)
        }
    }

    /// The coordinator of `key`'s account, while it has a session.
    func coordinator(for key: AccountKey) -> SessionCoordinator? {
        guard !signingOutAccounts.contains(key) else { return nil }
        return runtimes.sessions[key]?.coordinator
    }

    /// The accounts with a session now.
    var connectedAccounts: [AccountKey] { Array(runtimes.sessions.keys) }

    /// Whether any account has a call ringing, being placed or on.
    var hasLiveCall: Bool { calls.isBusy }

    /// Privacy settings are the device's, for every account on it.
    func applyPrivacyPreferences() {
        for active in runtimes.sessions.values {
            active.coordinator.sendsReadReceipts = preferences.sendsReadReceipts
            active.coordinator.sendsChatStates = preferences.sendsChatStates
        }
    }

    /// The shown account's push registration.
    var pushRegistrationStatus: PushRegistrationStatus {
        accounts.activeKey.flatMap { pushRegistrationStatuses[$0] } ?? .waiting
    }

    func setPushRegistrationStatus(_ status: PushRegistrationStatus, for key: AccountKey) {
        guard accounts[key] != nil, !signingOutAccounts.contains(key) else { return }
        pushRegistrationStatuses[key] = status
    }

    /// Every account's, as when the device could not get a token.
    func setPushRegistrationStatus(_ status: PushRegistrationStatus) {
        pushRegistrationStatuses = Dictionary(uniqueKeysWithValues: accounts.accounts.map { ($0.key, status) })
    }

    /// Whether any account could be sent a call push.
    var hasSignedInAccount: Bool {
        if accounts.isEmpty { return CredentialStore.readLegacySessionID(for: server) != .missing }
        return accounts.accounts.contains { !$0.needsSignIn }
    }

    init() {
        let preferences = Preferences()
        self.preferences = preferences
        notifications = NotificationController(preferences: preferences)
        restorer = AccountSessionRestorer(preferences: preferences)
        let accounts = ServerSettings.accounts
        let server = accounts.active?.origin ?? ServerSettings.current
        self.accounts = accounts
        self.server = server
        self.client = AuthClient(baseURL: server)
        runtimes = AccountRuntimes(hooks: .init(
            registry: { [weak self] in self?.accounts ?? AccountRegistry() },
            restore: { [weak self] account in
                guard let self, !self.signingOutAccounts.contains(account.key) else { return .unavailable }
                return await self.restorer.restore(account)
            },
            started: { [weak self] session, account in self?.wire(session, as: account) },
            stop: { [weak self] session in await self?.stop(session) },
            needsSignIn: { [weak self] key in
                guard let self, !self.signingOutAccounts.contains(key) else { return }
                self.accounts.setNeedsSignIn(key, true)
                // The shown account's sign-in does not wait for the others.
                Task { await self.settleShownAccount() }
            },
            // A call ends with its connection.
            isPinned: { $0.coordinator.calls.state.isLive || $0.coordinator.calls.wait.held?.phase.isOpen == true },
            // A call push waits on these: its call arrives on their stream.
            held: { [weak self] in self?.calls.heldAccounts ?? [] }
        ))
        userInput.onInput = { [weak self] instant in
            self?.runtimes.sessions.values.forEach { $0.coordinator.noteActivity(at: instant) }
        }
        userInput.onRefresh = { [weak self] in
            guard let self else { return }
            for active in runtimes.sessions.values {
                Task { await active.coordinator.refreshOwnPresence() }
            }
        }
        userInput.start()
        notifications.accounts = { [weak self] in self?.accounts ?? AccountRegistry() }
        notifications.mayPresentForAccount = { [weak self] target in
            guard let self else { return false }
            if let account = self.accounts.resolve(target) {
                return !self.signingOutAccounts.contains(account.key)
            }
            // A first launch after the account upgrade may still have
            // only a legacy credential, but a removed account must not ring.
            return self.accounts.isEmpty && self.signingOutAccounts.isEmpty
                && CredentialStore.readLegacySessionID(for: self.server) != .missing
        }
        notifications.onAuthorizationResult = { [weak self] permission in
            self?.notificationPermission = permission
        }
        notifications.isDoNotDisturb = { [weak self] target in
            guard let self else { return false }
            let active = if let target { liveSession(for: target) } else { session }
            return active?.coordinator.status.availability == .doNotDisturb
        }
        notifications.hasLiveSession = { [weak self] target in
            self?.liveSession(for: target)?.coordinator.connection == .online
        }
        notifications.onPushAction = { [weak self] owner, action in
            await self?.perform(action, for: .origin(owner.server, owner.account))
        }
        notifications.onOpenConversation = { [weak self] account, conversation in
            Task { await self?.perform(.open(conversation), for: account) }
        }
        notifications.onReply = { [weak self] account, conversation, text in
            await self?.perform(.reply(conversation, text), for: account)
        }
        notifications.onMarkRead = { [weak self] account, conversation in
            await self?.perform(.markRead(conversation), for: account)
        }
        notifications.onAnswerCall = { [weak self] account, sid in
            await self?.perform(.answerCall(sid: sid), for: account)
        }
        notifications.onDeclineCall = { [weak self] account, sid in
            await self?.perform(.declineCall(sid: sid), for: account)
        }
        notifications.onShowCall = { [weak self] account in
            await self?.perform(.showCall, for: account)
        }
        if !Self.isHostingTests {
            followBadge()
            followUnavailableAccounts()
        }
    }

    /// The live session of the account `target` names, shown or not.
    private func liveSession(for target: AccountTarget) -> ActiveSession? {
        guard let account = accounts.resolve(target), !signingOutAccounts.contains(account.key) else { return nil }
        return runtimes.sessions[account.key]
    }

    /// A notification action. One that arrives before its account has a
    /// session (the app was launched by the action, or the account is
    /// paused) waits for it instead of being dropped. Actions only ever run
    /// as the account they were posted for.
    enum NotificationAction: Sendable {
        case open(ConversationID)
        case reply(ConversationID, String)
        case markRead(ConversationID)
        case answerCall(sid: String)
        case declineCall(sid: String)
        /// A tap on the ring itself: show the account the call is on.
        case showCall

        /// Whether the action is about what is on screen, so its account
        /// is shown. A reply or Mark as Read never swaps the shown account
        /// behind the person's back, and an answered call runs on its own
        /// account whichever is shown (`DeviceCalls` shows it on a phone).
        var showsAccount: Bool {
            switch self {
            case .open, .showCall: true
            case .reply, .markRead, .answerCall, .declineCall: false
            }
        }

        /// Whether the notification action opens the app (its
        /// `.foreground` option).
        var bringsAppForward: Bool {
            switch self {
            case .open, .reply, .answerCall, .showCall: true
            case .markRead, .declineCall: false
            }
        }
    }

    func perform(_ action: NotificationAction, for target: AccountTarget) async {
        guard let owner = accounts.resolve(target) else {
            // The first launch after the upgrade to accounts registers the
            // account only once its session is restored: wait for that.
            if accounts.isEmpty, signingOutAccounts.isEmpty, CredentialStore.readLegacySessionID(for: server) != .missing {
                pendingNotificationActions.append((target, action))
            }
            // Otherwise an account this device no longer has, or a target
            // two accounts could own: never guess.
            return
        }
        guard !owner.needsSignIn, !signingOutAccounts.contains(owner.key) else { return }
        guard let active = runtimes.sessions[owner.key] else {
            // Not restored yet, or paused. A decline is for a call ringing
            // now, and an account with no session has none.
            switch action {
            case .declineCall, .showCall: return
            case .open, .reply, .markRead, .answerCall: break
            }
            pendingNotificationActions.append((.key(owner.key), action))
            // Showing the account restores it, and its session runs the
            // action. Mark as Read from the Lock Screen waits until the
            // person next shows a paused account.
            if action.bringsAppForward { await switchAccount(to: owner.key) }
            return
        }
        let coordinator = active.coordinator
        if action.showsAccount, session !== active {
            guard await switchAccount(to: owner.key) else { return }
        }
        guard accounts[owner.key] != nil, !signingOutAccounts.contains(owner.key),
              runtimes.sessions[owner.key] === active else { return }
        switch action {
        case let .open(conversation):
            active.navigation.open(conversation)
        case let .reply(conversation, text):
            await coordinator.send(Draft(text: text), in: conversation)
        case let .markRead(conversation):
            await coordinator.markDisplayed(conversation)
            clearNotifications(of: conversation, for: owner)
        case let .answerCall(sid):
            // Only the call that rang: by now another may hold the slot.
            _ = await coordinator.calls.answer(sid: sid)
        case let .declineCall(sid):
            // Decline is for a call still ringing, never one since answered.
            guard case .incoming = coordinator.calls.state else { return }
            await coordinator.calls.end(sid: sid)
        case .showCall:
            break
        }
    }

    /// Registration follows each account's connection, even on a launch
    /// without a scene.
    private func followConnection(of active: ActiveSession) {
        let isOnline = withObservationTracking {
            active.coordinator.connection == .online
        } onChange: { [weak self, weak active] in
            Task { @MainActor in
                guard let self, let active else { return }
                self.followConnection(of: active)
            }
        }
        guard runtimes.sessions[active.account.key] === active,
              !signingOutAccounts.contains(active.account.key) else { return }
        // Several buffered connection events can arrive before this task
        // rearms. Process a final online state even if the offline state
        // between two online states was not observed.
        if isOnline {
            restartPushRegistration?(active.account.key)
        }
    }

    /// An account that could not be asked about is asked again, whoever
    /// started its restoration.
    private func followUnavailableAccounts() {
        let isEmpty = withObservationTracking {
            runtimes.unavailable.isEmpty
        } onChange: { [weak self] in
            Task { @MainActor in self?.followUnavailableAccounts() }
        }
        if !isEmpty { retryUnavailableAccounts() }
    }

    /// The app's badge counts every connected account, shown or not.
    private func followBadge() {
        let total = withObservationTracking {
            runtimes.sessions.values.reduce(0) { $0 + $1.coordinator.unread.total }
        } onChange: { [weak self] in
            Task { @MainActor in self?.followBadge() }
        }
        notifications.setBadge(total)
    }

    /// Brings `key`'s session up for a call push that waits on it, and
    /// wakes its connection: a session kept through suspension can still
    /// say online on a dead socket, and no scene comes to probe it on a
    /// push wake. With no key, the push's account is not known yet.
    private func callSlot(for key: AccountKey?) async -> PushedCalls.Slot {
        guard let key else {
            // Only an install from before accounts can still gain the
            // account: its credential becomes one when it is restored.
            guard accounts.isEmpty, CredentialStore.readLegacySessionID(for: server) != .missing else { return .gone }
            await ensureSession()
            return .unavailable
        }
        guard let account = accounts[key], !account.needsSignIn, !signingOutAccounts.contains(key) else { return .gone }
        await runtimes.sync(awaiting: key)
        updateVoIPPush()
        retryUnavailableAccounts()
        guard !signingOutAccounts.contains(key) else { return .gone }
        guard let active = runtimes.sessions[key] else {
            // Offline restoration and a keychain locked before first unlock
            // are temporary; a refused or missing credential is not.
            if accounts[key]?.needsSignIn != false || CredentialStore.readSessionID(for: key) == .missing { return .gone }
            return .unavailable
        }
        active.coordinator.resume()
        return .ready(active.coordinator.calls)
    }

    /// A call was answered on `key`'s account, on a phone: it is shown,
    /// unless the person is in the middle of signing in.
    private func showAnsweredCall(on key: AccountKey) async {
        if case .authorizing = phase { return }
        guard !isAddingAccount else { return }
        await switchAccount(to: key)
    }

    // MARK: - Lifecycle

    /// Restores every account's session, or shows sign-in.
    func bootstrap() async {
        // A push may already have restored the sessions. The first scene
        // still loads providers when sign-in needs them; recreated windows
        // share that work.
        guard !Self.isHostingTests, !hasBootstrapped, !isBootstrapping else { return }
        isBootstrapping = true
        defer { isBootstrapping = false }
        DecryptedFileStore.purge()
        // Before any account exists the sign-in server is resolved first:
        // a credential from before accounts is found by that URL.
        if accounts.isEmpty { await loadProviders() }
        _ = await ensureSession()
        hasBootstrapped = true
    }

    /// Brings every account's session up and returns the shown one's. The
    /// UI and a push wake share the work; an account that could not be
    /// asked about (offline, keychain locked) is asked again.
    @discardableResult
    func ensureSession() async -> ActiveSession? {
        guard !Self.isHostingTests else { return nil }
        await restoreSessions()
        updateVoIPPush()
        retryUnavailableAccounts()
        return session
    }

    /// Returns once the shown account has settled. The others carry on in
    /// the background: one account's unreachable server never holds up the
    /// shown account's shell, sign-in or call push.
    private func restoreSessions() async {
        if let shown = accounts.activeKey {
            await runtimes.sync(awaiting: shown)
        } else {
            await restoreLegacySession()
        }
        await settleShownAccount()
    }

    /// Moves between the launch screen, the shell and sign-in as the shown
    /// account gains or loses its session. Never interrupts a sign-in.
    private func settleShownAccount() async {
        if case .authorizing = phase { return }
        guard !isAddingAccount, let shown = accounts.active else { return }
        if session != nil {
            if phase != .signedIn {
                errorMessage = nil
                phase = .signedIn
            }
            return
        }
        // Only out of the launch screen or the shell: a server picked on
        // the sign-in screen stays picked.
        guard phase == .launching || phase == .signedIn else { return }
        if shown.needsSignIn {
            await showSignIn(on: shown.origin)
        } else if case let .unreachable(message) = restorer.failures[shown.key] {
            // Sign-in offers Retry and the other accounts.
            errorMessage = message
            await showSignIn(on: shown.origin)
        } else {
            phase = .launching
        }
    }

    private var needsRetry: Bool {
        if accounts.isEmpty {
            return phase == .launching && CredentialStore.readLegacySessionID(for: server) == .unavailable
        }
        return !runtimes.unavailable.isEmpty
    }

    private func retryUnavailableAccounts() {
        guard retryTask == nil, needsRetry else { return }
        retryTask = Task { [weak self] in
            var delay = 1.0
            while let self, self.needsRetry {
                do { try await Task.sleep(for: .seconds(delay)) } catch { break }
                delay = min(delay * 2, 30)
                await self.restoreSessions()
            }
            self?.retryTask = nil
        }
    }

    /// A build without accounts kept one credential for the sign-in server.
    /// It becomes that account's, with the account's unsent messages, so an
    /// upgrade signs nobody out.
    private func restoreLegacySession() async {
        guard phase == .launching || phase == .signedOut, !isAddingAccount else { return }
        if let legacyRestoreTask { return await legacyRestoreTask.value }
        let generation = sessionGeneration
        let origin = server
        let client = client
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            @MainActor func isCurrent() -> Bool {
                guard !Task.isCancelled, self.sessionGeneration == generation else { return false }
                return self.server == origin && self.accounts.isEmpty
            }
            let stored: String
            switch CredentialStore.readLegacySessionID(for: origin) {
            case .stored(let value): stored = value
            case .missing:
                self.phase = .signedOut
                return
            case .unavailable:
                return
            }
            do {
                let restored = try await client.session(stored)
                guard isCurrent(), CredentialStore.readLegacySessionID(for: origin) == .stored(stored) else { return }
                guard let restored else {
                    CredentialStore.removeLegacy(for: origin)
                    self.phase = .signedOut
                    return
                }
                if await self.completeSignIn(restored, on: origin) {
                    CredentialStore.removeLegacy(for: origin)
                }
            } catch {
                guard isCurrent() else { return }
                // Keep an offline credential so the next push or Retry can restore it.
                self.errorMessage = error.localizedDescription
                self.phase = .signedOut
            }
        }
        legacyRestoreTask = task
        await task.value
        if legacyRestoreTask == task { legacyRestoreTask = nil }
    }

    private func fenceSessionRestore() {
        sessionGeneration += 1
        legacyRestoreTask?.cancel()
        legacyRestoreTask = nil
    }

    func sceneActivityChanged(isActive: Bool) {
        notifications.isAppActive = isActive
        if isActive {
            notifications.refreshAuthorizationStatus()
            userInput.appBecameActive()
            for active in runtimes.sessions.values { active.coordinator.resume() }
            if hasBootstrapped { Task { await ensureSession() } }
        }
        tellSessionsWhoIsLookedAt()
    }

    func performNotificationAction(_ action: NotificationControl.Action) {
        switch action {
        case .requestPermission:
            let request = NotificationPermissionRequest(
                notificationsEnabled: preferences.notificationsEnabled,
                preferenceRevision: preferences.notificationPreferenceRevision
            )
            Task {
                let permission = await notifications.requestAuthorization()
                if request.shouldEnable(after: permission, currentRevision: preferences.notificationPreferenceRevision) {
                    preferences.notificationsEnabled = true
                }
            }
        case .setEnabled(let enabled):
            preferences.notificationsEnabled = enabled
        }
    }

    // MARK: - Accounts

    /// Shows `key`'s account. Every session keeps running, a call
    /// included; a paused account is connected. False for an unknown account.
    @discardableResult
    func switchAccount(to key: AccountKey) async -> Bool {
        guard let account = accounts[key], !signingOutAccounts.contains(key) else { return false }
        let previous = session
        if accounts.activeKey == key {
            if isAddingAccount { await cancelAddAccount() }
            return true
        }
        fenceSessionRestore()
        cancelSignIn()
        isAddingAccount = false
        // The sheet the switch was made from must not come back with the account.
        previous?.navigation.sheet = nil
        accounts.select(key)
        shownAccountChanged(from: previous)
        await show(account)
        return true
    }

    /// Brings `account` on screen: its shell, the launch screen while it is
    /// restored, or sign-in when it must sign in again.
    private func show(_ account: Account) async {
        errorMessage = nil
        if account.needsSignIn {
            await showSignIn(on: account.origin)
        } else {
            guard session == nil else {
                // Already connected: nothing to wait for.
                phase = .signedIn
                runtimes.reconcile()
                retryUnavailableAccounts()
                return
            }
            phase = .launching
            await ensureSession()
        }
    }

    /// What follows the shown session lets go of `previous`, and takes up
    /// the one shown now.
    private func shownAccountChanged(from previous: ActiveSession?) {
        if previous != nil {
            DecryptedFileStore.purge()
            Task { await pdfAttachments.purge() }
        }
        // A call stays on its account, whichever is shown.
        calls.shownAccountChanged()
        tellSessionsWhoIsLookedAt()
    }

    /// Only the shown account is being looked at, and only while the app is
    /// in front: another account's open conversation must not count as
    /// read. One update runs after another and each reads who is shown when
    /// it runs, so quick switches back and forth end on the truth.
    private func tellSessionsWhoIsLookedAt() {
        let previous = appActivityUpdate
        appActivityUpdate = Task { [weak self] in
            await previous?.value
            guard let self else { return }
            for active in Array(self.runtimes.sessions.values) {
                let isLookedAt = self.session === active && self.notifications.isAppActive
                await active.coordinator.setAppActive(isLookedAt)
            }
        }
    }

    /// Signs in to one more account, over the shell: every session keeps
    /// running, and Cancel just closes sign-in.
    func beginAddAccount() async {
        guard !isAddingAccount else { return }
        fenceSessionRestore()
        // Sign-in is a sheet over the shell, which shows one at a time.
        session?.navigation.sheet = nil
        isAddingAccount = true
        errorMessage = nil
        await showSignIn(on: ServerSettings.current)
    }

    /// Whether sign-in is offered over the shown account's shell.
    var isSigningInOverShell: Bool {
        guard session != nil else { return false }
        switch phase {
        case .signedOut, .authorizing: return true
        case .launching, .signedIn: return false
        }
    }

    func cancelAddAccount() async {
        guard isAddingAccount || isSigningInOverShell else { return }
        fenceSessionRestore()
        cancelSignIn()
        isAddingAccount = false
        if let active = accounts.active {
            await show(active)
        } else {
            phase = .signedOut
        }
    }

    // MARK: - Server

    /// Signs in to another domain: a typed domain, address or server URL is
    /// resolved through XEP-0156 discovery.
    func changeServer(to input: String) async {
        // Only the sign-in screen picks a server; a live account keeps its own.
        guard phase != .signedIn else { return }
        let next: URL
        do {
            next = try await HomeServerDiscovery.resolve(input)
        } catch {
            errorMessage = error.localizedDescription
            return
        }
        ServerSettings.save(next)
        guard next != server else {
            await loadProviders()
            return
        }
        fenceSessionRestore()
        cancelSignIn()
        setServer(next)
        phase = .signedOut
        await loadProviders()
    }

    private func setServer(_ next: URL) {
        guard next != server else { return }
        server = next
        client = AuthClient(baseURL: next)
    }

    private func showSignIn(on server: URL) async {
        setServer(server)
        phase = .signedOut
        if providersServer != server { await loadProviders() }
    }

    /// Before any server is saved, the default domain is resolved to its
    /// server and saved, so credentials and push wakes find it by the same
    /// URL afterwards. A failure leaves the domain's own origin in place for
    /// a later retry.
    private func resolveDefaultServerIfNeeded() async {
        guard ServerSettings.stored == nil,
              let resolved = try? await HomeServerDiscovery.resolve(ServerSettings.defaultDomain),
              ServerSettings.stored == nil
        else { return }
        ServerSettings.save(resolved)
        guard accounts.isEmpty else { return }
        setServer(resolved)
    }

    private func loadProviders() async {
        await resolveDefaultServerIfNeeded()
        isLoadingProviders = true
        defer { isLoadingProviders = false }
        let server = server
        do {
            let loaded = try await client.providers()
            guard server == self.server else { return }
            providers = loaded
            providersServer = server
            errorMessage = nil
        } catch {
            guard server == self.server else { return }
            providers = []
            providersServer = nil
            errorMessage = error.localizedDescription
        }
    }

    func retryProviders() async {
        await loadProviders()
        if case .signedOut = phase {
            // The shown account may be reachable again. The server on the
            // sign-in screen stays whichever the person picked.
            await ensureSession()
            // Still not: loading the providers must not hide why.
            if session == nil, !isAddingAccount, let shown = accounts.activeKey,
               case let .unreachable(message) = restorer.failures[shown] {
                errorMessage = message
            }
        }
    }

    // MARK: - Sign in

    /// Starts RFC 8628 device authorization and returns the page to open.
    func beginSignIn(with provider: AuthProvider) async -> URL? {
        fenceSessionRestore()
        cancelSignIn()
        errorMessage = nil
        do {
            let authorization = try await client.startDeviceAuthorization(provider: provider)
            phase = .authorizing(authorization)
            poll(authorization)
            return client.verificationURL(for: authorization)
        } catch {
            errorMessage = error.localizedDescription
            return nil
        }
    }

    func verificationURL() -> URL? {
        guard case let .authorizing(authorization) = phase else { return nil }
        return client.verificationURL(for: authorization)
    }

    func cancelSignIn() {
        pollTask?.cancel()
        pollTask = nil
        if case .authorizing = phase {
            phase = .signedOut
        }
    }

    private func poll(_ authorization: DeviceAuthorization) {
        // The flow's own client and server: a session starting meanwhile
        // never changes where the device code and the new credential go.
        let client = client
        let origin = server
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: UInt64(authorization.interval) * 1_000_000_000)
                guard let self, self.isCurrent(authorization) else { return }
                do {
                    let result = try await client.poll(authorization)
                    // Cancel, another provider or a server change may have
                    // happened during the request; commit nothing if so.
                    guard self.isCurrent(authorization) else { return }
                    guard case let .complete(sessionID) = result else { continue }
                    let restored = try await client.session(sessionID)
                    guard self.isCurrent(authorization) else { return }
                    guard let loaded = restored else {
                        self.errorMessage = "The server did not return a session. Try again."
                        self.phase = .signedOut
                        return
                    }
                    await self.completeSignIn(loaded, on: origin)
                    return
                } catch let error as URLError where error.code == .networkConnectionLost || error.code == .timedOut {
                    continue
                } catch {
                    guard self.isCurrent(authorization) else { return }
                    self.errorMessage = error.localizedDescription
                    self.phase = .signedOut
                    return
                }
            }
        }
    }

    /// Whether `authorization` is still the sign-in in progress.
    private func isCurrent(_ authorization: DeviceAuthorization) -> Bool {
        !Task.isCancelled && phase == .authorizing(authorization)
    }

    /// `auth` is a fresh answer from `origin`: records its account, keeps
    /// the credential under it and starts its session, replacing any the
    /// account had. The account is shown; a call on another account goes
    /// on. False when the answer cannot be used.
    @discardableResult
    private func completeSignIn(_ auth: AuthSession, on origin: URL) async -> Bool {
        guard let jid = ActiveSession.jid(of: auth) else { return failSignIn() }
        var account = accounts[AccountKey(origin: origin, jid: jid)] ?? Account(origin: origin, jid: jid)
        account.needsSignIn = false
        if signingOutAccounts.contains(account.key) {
            Task { try? await AuthClient(baseURL: origin).logout(auth.sessionID) }
            errorMessage = "Sign-out for \(jid) is still in progress. Try again shortly."
            phase = .signedOut
            return false
        }
        if runtimes.sessions[account.key]?.coordinator.calls.state.isLive == true {
            // Its session would be replaced, and the call would end with it.
            // The session just made is not kept: its server forgets it.
            Task { try? await AuthClient(baseURL: origin).logout(auth.sessionID) }
            errorMessage = "\(jid) is on a call. End the call to sign in to it again."
            phase = .signedOut
            return false
        }
        guard let active = ActiveSession(auth: auth, account: account, preferences: preferences) else {
            return failSignIn()
        }
        // An account that could not keep its credential still runs now and
        // signs in again at the next launch.
        let saved = CredentialStore.save(auth.sessionID, for: account)
        let previous = session
        if previous != nil { fenceSessionRestore() }
        accounts.upsertAndSelect(account)
        restorer.forget(account.key)
        ServerSettings.save(origin)
        pollTask = nil
        isAddingAccount = false
        // The sign-in is over; what shows next follows the shown account.
        phase = .launching
        await runtimes.install(active, for: account)
        guard accounts[account.key] != nil, !signingOutAccounts.contains(account.key) else { return false }
        if session !== previous { shownAccountChanged(from: previous) }
        if session != nil {
            errorMessage = nil
            phase = .signedIn
        } else if let shown = accounts.active {
            await show(shown)
        }
        updateVoIPPush()
        return saved
    }

    private func failSignIn() -> Bool {
        errorMessage = "The server returned an invalid account or connection address."
        phase = .signedOut
        return false
    }

    // MARK: - Session

    /// `active` has just become its account's session, shown or not.
    private func wire(_ active: ActiveSession, as account: Account) {
        active.coordinator.onAlert = { [weak self, weak active] alert in
            guard let self, let active, !self.signingOutAccounts.contains(account.key),
                  self.runtimes.sessions[account.key] === active else { return }
            self.notifications.post(
                alert, for: account, isVisible: self.isOnScreen(alert.conversation, in: active),
                sharedWithAnotherAccount: self.isSharedRoom(alert.conversation, besides: active))
        }
        active.coordinator.onAuthenticationFailed = { [weak self, weak active] in
            // Only that account's own session may expire it; a late callback
            // from a session already replaced must not sign the next one out.
            guard let self, let active else { return }
            Task { await self.expireSession(active) }
        }
        calls.started(active)
        followConnection(of: active)
        active.coordinator.start()
        if session === active, !isAddingAccount {
            switch phase {
            case .launching, .signedOut:
                // The shell does not wait for the other accounts.
                errorMessage = nil
                phase = .signedIn
            case .authorizing:
                // The shown account came back while the person was signing
                // in: that sign-in carries on over the shell, as one more
                // account, and can be cancelled.
                isAddingAccount = true
            case .signedIn:
                break
            }
        }
        if session !== active { tellSessionsWhoIsLookedAt() }
        updateVoIPPush()
        if preferences.notificationsEnabled {
            Task { await notifications.requestAuthorization() }
        } else {
            notifications.refreshAuthorizationStatus()
        }
        // Only this account's queued actions run; another account's wait
        // for its own session, never replayed as this one.
        let accounts = accounts
        let pending = pendingNotificationActions.filter { accounts.resolve($0.owner)?.key == account.key }
        pendingNotificationActions.removeAll { accounts.resolve($0.owner).map { $0.key == account.key } ?? true }
        Task {
            for entry in pending {
                await perform(entry.action, for: entry.owner)
            }
        }
    }

    /// Ends one account's session and nothing else: the other accounts,
    /// a sign-in in progress and another account's call are left alone.
    /// The account's unsent messages stay for its next session.
    private func stop(_ active: ActiveSession) async {
        await detach(active)
        await active.coordinator.stop()
        // Its call ended with it; only now is the line free.
        calls.stopped(active)
    }

    private func detach(_ active: ActiveSession) async {
        await finishPendingPushRegistration?(active.coordinator)
        #if os(macOS)
        active.callFloating.close()
        #endif
        pushRegistrationStatuses[active.account.key] = nil
    }

    /// Whether another connected account is in the same room, and so is
    /// told of the same messages.
    private func isSharedRoom(_ conversation: ConversationID, besides active: ActiveSession) -> Bool {
        guard conversation.isRoom else { return false }
        return runtimes.sessions.values.contains { other in
            guard other !== active else { return false }
            let directory = other.coordinator.directory
            return directory.channels.contains { $0.conversation == conversation }
                || directory.groupDMs.contains { $0.conversation == conversation }
        }
    }

    private func isOnScreen(_ conversation: ConversationID, in active: ActiveSession) -> Bool {
        notifications.isAppActive && session === active && active.coordinator.unread.activeConversation == conversation
    }

    private func updateVoIPPush() {
        #if os(iOS)
        setVoIPPushEnabled?(hasSignedInAccount)
        #endif
    }

    /// Signs an account out of this device without switching to it. Only
    /// removing the shown account changes the shell or cancels sign-in.
    func signOut(_ key: AccountKey) async {
        guard let account = accounts[key], signingOutAccounts.insert(key).inserted else { return }
        defer { signingOutAccounts.remove(key) }

        // Fence a pending registrar while its account still exists. No new
        // registration can start: coordinator(for:) hides this account.
        if let active = runtimes.sessions[key] {
            await finishPendingPushRegistration?(active.coordinator)
        }
        // The registration's node still says which delivered pushes were
        // for this account. Clear them before it moves to the retirement queue.
        await clearNotifications(of: account)

        let registry = accounts
        let shown = registry.activeKey == key
        let active = runtimes.sessions[key]
        let ownCredential = CredentialStore.readSessionID(for: key)
        let legacyCredential = CredentialStore.readLegacySessionID(for: account.origin)
        let hasOtherAccountOnOrigin = registry.accounts.contains { $0.key != key && $0.origin == account.origin }
        // A legacy credential was not keyed by JID. Do not remove the
        // credential of another account on the same server.
        let usesLegacy = if case let .stored(value) = legacyCredential {
            active?.auth.sessionID == value || (ownCredential == .missing && !hasOtherAccountOnOrigin)
        } else {
            ownCredential == .missing && !hasOtherAccountOnOrigin
        }
        let sessionID: String? = if let active {
            active.auth.sessionID
        } else if case let .stored(value) = ownCredential {
            value
        } else if usesLegacy, case let .stored(value) = legacyCredential {
            value
        } else {
            nil
        }

        if shown {
            fenceSessionRestore()
            cancelSignIn()
            isAddingAccount = false
        }
        let generation = sessionGeneration
        pendingNotificationActions.removeAll { registry.resolve($0.owner)?.key == key }
        accounts.remove(key)
        CredentialStore.remove(for: key)
        if usesLegacy { CredentialStore.removeLegacy(for: account.origin) }

        let owner = PushRegistrationStore.Owner(server: account.origin, account: account.jid)
        for kind in PushTokenKind.allCases { PushRegistrationStore.retire(owner, kind: kind) }
        await runtimes.remove(key) { [weak self] session in
            await self?.detach(session)
            for kind in PushTokenKind.allCases {
                for registration in PushRegistrationStore.pendingRetirements(for: owner, kind: kind) {
                    if await session.coordinator.disablePush(registration) {
                        PushRegistrationStore.removePendingRetirement(registration, for: owner, kind: kind)
                    }
                }
            }
            await session.coordinator.signOut()
            self?.calls.stopped(session)
        }
        // A pending call push may have been holding a paused account's
        // place on the line even though no session ever started.
        calls.forget(key)
        // A previously paused account has no coordinator to clear its
        // outbox. Wait for the runtime's restore/stop chain first so that
        // no old session can rewrite the file after it is deleted.
        FileOutboxStore.removeApplicationSupport(
            for: account, includingLegacy: !accounts.accounts.contains { $0.jid == account.jid })
        // A stale restoration could have migrated the legacy credential
        // while it was being stopped. It no longer belongs on this device.
        CredentialStore.remove(for: key)
        // Without a live session, retirement remains queued. In either
        // case the registration no longer routes this account's pushes.
        for kind in PushTokenKind.allCases { PushRegistrationStore.retire(owner, kind: kind) }
        restorer.forget(key)
        pushRegistrationStatuses[key] = nil
        updateVoIPPush()
        runtimes.reconcile()

        if shown, generation == sessionGeneration, !isAddingAccount {
            shownAccountChanged(from: active)
            if let next = accounts.active {
                await show(next)
            } else {
                notifications.clearAll()
                await showSignIn(on: account.origin)
            }
        }
        // Last, and always to the removed account's own server. This uses
        // the old credential, never the sign-in screen's current server.
        if let sessionID { try? await AuthClient(baseURL: account.origin).logout(sessionID) }
    }

    /// The server rejected the account's credential: forget it and ask
    /// again. Only if `expired` is still that account's session, checked
    /// here and not at the callback, so one installed in between survives.
    /// Another account being shown stays shown.
    private func expireSession(_ expired: ActiveSession) async {
        let account = expired.account
        guard runtimes.sessions[account.key] === expired,
              !signingOutAccounts.contains(account.key) else { return }
        let wasShown = session === expired
        CredentialStore.remove(for: account.key)
        accounts.setNeedsSignIn(account.key, true)
        if wasShown { shownAccountChanged(from: expired) }
        // Stops it, and connects a paused account in its place.
        runtimes.reconcile()
        await clearNotifications(of: account)
        updateVoIPPush()
        // Signed in again meanwhile: nothing has expired any more.
        guard wasShown, accounts.activeKey == account.key, !isAddingAccount,
              accounts[account.key]?.needsSignIn == true, session == nil
        else { return }
        cancelSignIn()
        await showSignIn(on: account.origin)
        errorMessage = "Your session expired. Sign in again."
    }

    private func clearNotifications(of account: Account) async {
        let accounts = accounts
        await notifications.clear { accounts.resolve($0)?.key == account.key }
    }

    /// A conversation read as `account` clears that account's notifications
    /// for it, not another account's in the same room.
    private func clearNotifications(of conversation: ConversationID, for account: Account) {
        let accounts = accounts
        notifications.clear(conversation) { accounts.resolve($0)?.key == account.key }
    }
}
