import Foundation
import Observation
import WaddleKit

/// App-wide state: the accounts on this device, which one is shown,
/// whether it is signed in, and its live session once it is. One account's
/// session is live at a time; the others keep their credentials, unsent
/// messages and push registrations until the person switches to them.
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
    /// The server sign-in uses; while signed in, the live account's.
    private(set) var server: URL
    /// Every account on this device, and which one is shown.
    private(set) var accounts: AccountRegistry {
        didSet {
            if accounts != oldValue { ServerSettings.save(accounts) }
        }
    }
    /// Signing in to one more account: the sign-in screen offers Cancel,
    /// and nothing is restored behind it.
    private(set) var isAddingAccount = false
    private(set) var providers: [AuthProvider] = []
    private(set) var isLoadingProviders = false
    var errorMessage: String?
    var pushRegistrationStatus: PushRegistrationStatus = .waiting
    private(set) var notificationPermission: NotificationControl.Permission = .undetermined
    private(set) var session: ActiveSession?
    @ObservationIgnored var finishPendingPushRegistration: (@MainActor (SessionCoordinator) async -> Void)?

    @ObservationIgnored var restartPushRegistration: (@MainActor () -> Void)?
    @ObservationIgnored var setVoIPPushEnabled: (@MainActor (Bool) -> Void)?

    let notifications: NotificationController
    @ObservationIgnored private let userInput = UserInputMonitor()
    @ObservationIgnored private let pdfAttachments = PDFAttachmentStore.shared
    @ObservationIgnored private lazy var ringer = CallRinger(notifications: notifications)
    #if os(iOS)
    @ObservationIgnored private lazy var systemCalls = makeSystemCalls()
    @ObservationIgnored private var pendingCallPushes: [String: CallPush] = [:]
    @ObservationIgnored private var pushDeadlines: [String: Task<Void, Never>] = [:]
    @ObservationIgnored private var finishedCallPushes: [CallPush] = []
    @ObservationIgnored private var pendingCallDeclines: [String: CallPush] = [:]
    #endif
    let preferences: Preferences

    @ObservationIgnored private var pollTask: Task<Void, Never>?
    @ObservationIgnored private var isBootstrapping = false
    @ObservationIgnored private var hasBootstrapped = false
    @ObservationIgnored private var restoreTask: Task<ActiveSession?, Never>?
    @ObservationIgnored private var sessionGeneration = 0
    @ObservationIgnored private var pendingNotificationActions: [(owner: AccountTarget, action: NotificationAction)] = []
    @ObservationIgnored private var client: AuthClient
    /// The server `providers` were loaded from.
    @ObservationIgnored private var providersServer: URL?

    init() {
        let preferences = Preferences()
        self.preferences = preferences
        notifications = NotificationController(preferences: preferences)
        let accounts = ServerSettings.accounts
        let server = accounts.active?.origin ?? ServerSettings.current
        self.accounts = accounts
        self.server = server
        self.client = AuthClient(baseURL: server)
        userInput.onInput = { [weak self] instant in
            self?.session?.coordinator.noteActivity(at: instant)
        }
        userInput.onRefresh = { [weak self] in
            guard let coordinator = self?.session?.coordinator else { return }
            Task { await coordinator.refreshOwnPresence() }
        }
        userInput.start()
        notifications.onAuthorizationResult = { [weak self] permission in
            self?.notificationPermission = permission
        }
        notifications.isDoNotDisturb = { [weak self] target in
            guard let self else { return false }
            let active = if let target { notificationSession(for: target) } else { session }
            return active?.coordinator.status.availability == .doNotDisturb
        }
        notifications.hasLiveSession = { [weak self] target in
            self?.notificationSession(for: target)?.coordinator.connection == .online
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
    }

    private func notificationSession(for target: AccountTarget) -> ActiveSession? {
        guard let active = session else { return nil }
        let key: AccountKey? = switch target {
        case let .key(key): key
        case let .origin(origin, jid): AccountKey(origin: origin, jid: jid)
        case .jid: accounts.resolve(target)?.key
        }
        return key == active.account.key ? active : nil
    }

    /// A notification action. One that arrives before its account's session
    /// exists (the app was launched by the action, or another account is
    /// shown) waits for it instead of being dropped. Actions only ever run
    /// as the account they were posted for.
    enum NotificationAction: Sendable {
        case open(ConversationID)
        case reply(ConversationID, String)
        case markRead(ConversationID)
        case answerCall(sid: String)
        case declineCall(sid: String)

        /// Whether the notification action opens the app (its
        /// `.foreground` option), so its account can be shown.
        var bringsAppForward: Bool {
            switch self {
            case .open, .reply, .answerCall: true
            case .markRead, .declineCall: false
            }
        }
    }

    func perform(_ action: NotificationAction, for target: AccountTarget) async {
        guard let owner = accounts.resolve(target) else {
            // The first launch after the upgrade to accounts registers the
            // account only once its session is restored: wait for that.
            if session == nil, accounts.isEmpty { pendingNotificationActions.append((target, action)) }
            // Otherwise an account this device no longer has, or a target
            // two accounts could own: never guess.
            return
        }
        guard !owner.needsSignIn else { return }
        guard let active = session, active.account.key == owner.key else {
            // A decline is for a call ringing now; another account's call
            // never rings here, so there is nothing to decline.
            if case .declineCall = action { return }
            pendingNotificationActions.append((.key(owner.key), action))
            // Without a session the selected account's restoration runs the
            // action. One that brings the app forward brings its account in,
            // unless a call is on; Mark as Read from the Lock Screen never
            // swaps the shown account behind the person's back, and runs
            // when they next switch to it.
            if action.bringsAppForward, session != nil || accounts.activeKey != owner.key {
                await switchAccount(to: owner.key)
            }
            return
        }
        let coordinator = active.coordinator
        switch action {
        case let .open(conversation):
            active.navigation.open(conversation)
        case let .reply(conversation, text):
            await coordinator.send(Draft(text: text), in: conversation)
        case let .markRead(conversation):
            await coordinator.markDisplayed(conversation)
            if session === active { notifications.clear(conversation) }
        case let .answerCall(sid):
            // Only the call that rang: by now another may hold the slot.
            _ = await coordinator.calls.answer(sid: sid)
        case let .declineCall(sid):
            // Decline is for a call still ringing, never one since answered.
            guard case .incoming = coordinator.calls.state else { return }
            await coordinator.calls.end(sid: sid)
        }
    }

    /// Keeps the ringer, and on an iPhone or iPad the system's call screen,
    /// in step with `active`'s call slot for as long as it is the session;
    /// whoever ends the session stops both.
    private func followCalls(of active: ActiveSession) {
        let coordinator = active.coordinator
        let (state, isDoNotDisturb, isMediaConnected, isMuted, _) = withObservationTracking {
            (
                coordinator.calls.state, coordinator.status.availability == .doNotDisturb,
                active.callMedia.phase == .connected, active.callMedia.isMicrophoneMutedByChoice,
                coordinator.directory.channels
            )
        } onChange: { [weak self, weak active] in
            Task { @MainActor in
                guard let self, let active else { return }
                self.followCalls(of: active)
            }
        }
        guard session === active else { return }
        #if os(iOS)
        // A proposal and its end can both arrive before this observer runs.
        // A finished invitation must not keep the pre-session screen ringing,
        // nor an answer given before the session waiting on it: the stream
        // has said the call is over, unlike a push deadline passing.
        for (sid, push) in pendingCallPushes where coordinator.calls.isFinished(sid: sid) {
            expireCallPush(push, cancellingAnswer: true)
        }
        systemCalls.update(state: state, isMediaConnected: isMediaConnected, isMuted: isMuted, isDoNotDisturb: isDoNotDisturb)
        systemCalls.refreshName()
        for sid in Array(pendingCallPushes.keys) where state.isLive && state.sid == sid {
            pushDeadlines.removeValue(forKey: sid)?.cancel()
            pendingCallPushes[sid] = nil
        }
        #else
        _ = (isMediaConnected, isMuted)
        #endif
        ringer.show(CallAlert(state: state, isDoNotDisturb: isDoNotDisturb).map { alert in
            var callerName = ""
            if case .ring(let ring) = alert { callerName = coordinator.directory.title(for: .direct(ring.from)) }
            return .init(alert: alert, account: active.account, callerName: callerName)
        })
    }

    /// Registration follows the connection even on a launch without a scene.
    private func followConnection(of active: ActiveSession) {
        let isOnline = withObservationTracking {
            active.coordinator.connection == .online
        } onChange: { [weak self, weak active] in
            Task { @MainActor in
                guard let self, let active else { return }
                self.followConnection(of: active)
            }
        }
        guard session === active else { return }
        // Several buffered connection events can arrive before this task
        // rearms. Process a final online state even if the offline state
        // between two online states was not observed.
        if isOnline {
            restartPushRegistration?()
        }
    }

    #if os(iOS)
    /// The system may act before there is a signed-in session.
    private func makeSystemCalls() -> SystemCallCenter {
        let center = SystemCallCenter()
        center.handlers = .init(
            answer: { [weak self] sid in
                guard let active = self?.session, active.coordinator.connection == .online else { return false }
                return await active.coordinator.calls.answer(sid: sid)
            },
            end: { [weak self] sid in await self?.session?.coordinator.calls.end(sid: sid) },
            finish: { [weak self] sid, decline in self?.finishSystemCall(sid: sid, decline: decline) },
            expirePush: { [weak self] sid in
                guard let self, let push = self.pendingCallPushes[sid] else { return }
                self.expireCallPush(push)
            },
            setMuted: { [weak self] sid, isMuted in
                guard let active = self?.session, active.coordinator.calls.state.sid == sid else { return }
                await active.callMedia.setMicrophone(!isMuted)
            },
            isReady: { [weak self] sid in
                guard let active = self?.session else { return false }
                return active.coordinator.connection == .online && active.coordinator.calls.state.sid == sid
                    && active.coordinator.calls.state.isLive
            },
            state: { [weak self] in self?.session?.coordinator.calls.state ?? .idle },
            isFinished: { [weak self] sid in
                self?.session?.coordinator.calls.isFinished(sid: sid) == true
                    || self?.finishedCallPushes.contains(where: { $0.sid == sid }) == true
            },
            name: { [weak self] conversation in
                self?.session?.coordinator.directory.title(for: conversation)
                    ?? DirectoryStore().title(for: conversation)
            }
        )
        return center
    }

    /// Reports before any network work, including when no scene was created.
    func receiveCallPush(_ push: CallPush?, callerName: String, completion: @escaping @MainActor () -> Void) {
        let verdict = systemCalls.receive(push, callerName: callerName, completion: completion)
        guard verdict == .awaiting, let push else { return }
        pendingCallPushes[push.sid] = push
        // Start the clock before restoration: authentication can take longer
        // than the invitation has left to ring.
        pushDeadlines[push.sid] = Task { [weak self] in
            do {
                while !push.isExpired(at: .now) {
                    try await Task.sleep(for: .seconds(min(60, max(0, push.expires.timeIntervalSinceNow))))
                }
            } catch { return }
            guard let self, self.pendingCallPushes[push.sid] == push else { return }
            self.expireCallPush(push)
        }
        let generation = sessionGeneration
        Task { [weak self] in
            guard let self else { return }
            var backoff = 0.5
            while self.pendingCallPushes[push.sid] == push {
                guard self.sessionGeneration == generation else {
                    self.expireCallPush(push, cancellingAnswer: true)
                    return
                }
                guard !Task.isCancelled, !push.isExpired(at: .now) else {
                    self.expireCallPush(push)
                    return
                }
                let active = await self.ensureSession()
                guard self.sessionGeneration == generation else {
                    self.expireCallPush(push, cancellingAnswer: true)
                    return
                }
                guard !push.isExpired(at: .now) else {
                    self.expireCallPush(push)
                    return
                }
                guard self.pendingCallPushes[push.sid] == push else { return }
                guard let active, self.session === active else {
                    // Offline restoration and a keychain locked before first
                    // unlock are temporary; neither means the call is over.
                    if case .missing = self.storedCredential {
                        self.expireCallPush(push)
                        return
                    }
                    do {
                        try await Task.sleep(for: .seconds(min(backoff, max(0, push.expires.timeIntervalSinceNow))))
                    } catch {
                        self.expireCallPush(push)
                        return
                    }
                    backoff = min(backoff * 2, 2)
                    continue
                }
                guard self.owns(push, in: active) else {
                    self.rememberFinished(push)
                    self.expireCallPush(push, cancellingAnswer: true)
                    return
                }
                self.transferFinishedCallPushes(to: active)
                guard !active.coordinator.calls.isFinished(sid: push.sid) else {
                    self.expireCallPush(push)
                    return
                }
                if active.coordinator.calls.state.isLive && active.coordinator.calls.state.sid != push.sid {
                    // Leave the later stream proposal to the reducer's busy
                    // handling, which sends the caller its normal rejection.
                    self.expireCallPush(push)
                    return
                }
                // CallKit waits for the stream proposal to fill the slot;
                // push metadata never establishes protocol state. A session
                // kept through suspension can still say online on a dead
                // socket, and no scene comes to probe it on a push wake.
                active.coordinator.resume()
                return
            }
        }
    }

    private func owns(_ push: CallPush, in active: ActiveSession) -> Bool {
        PushRegistrationStore.account(forNode: push.node) == active.pushOwner
    }

    private func rememberFinished(_ push: CallPush) {
        if !finishedCallPushes.contains(where: { $0.sid == push.sid && $0.node == push.node }) {
            finishedCallPushes.append(push)
            if finishedCallPushes.count > 32 { finishedCallPushes.removeFirst() }
        }
        if let active = session, owns(push, in: active) { active.coordinator.calls.markFinished(sid: push.sid) }
    }

    private func transferFinishedCallPushes(to active: ActiveSession) {
        for push in finishedCallPushes where owns(push, in: active) {
            active.coordinator.calls.markFinished(sid: push.sid)
        }
        for (sid, push) in pendingCallDeclines where owns(push, in: active) {
            _ = active.coordinator.calls.declinePushedCall(sid: sid)
            pendingCallDeclines[sid] = nil
        }
    }

    private func expireCallPush(_ push: CallPush, cancellingAnswer: Bool = false) {
        // Once adopted, the slot owns the call's unanswered timer.
        guard pendingCallPushes[push.sid] == push else { return }
        if let active = session, active.coordinator.calls.state.isLive,
           active.coordinator.calls.state.sid == push.sid, owns(push, in: active) {
            pendingCallPushes[push.sid] = nil
            pushDeadlines.removeValue(forKey: push.sid)?.cancel()
            return
        }
        // The push deadline ends this wake attempt and its system screen,
        // not the stream proposal's independent ring window. Unlike the
        // plan's blanket "past deadline is over", do not suppress a later
        // proposal when restoration never succeeded (or the slot was busy).
        // A pending system answer instead has its own CallKit deadline.
        let isAnswerPending = systemCalls.pushExpired(sid: push.sid, cancellingAnswer: cancellingAnswer)
        // Keep the owner until an in-flight answer settles: the person can
        // still decline before a session exists, even after push expiry.
        if !isAnswerPending { pendingCallPushes[push.sid] = nil }
        pushDeadlines.removeValue(forKey: push.sid)?.cancel()
    }

    private func finishSystemCall(sid: String, decline: Bool) {
        if let push = pendingCallPushes.removeValue(forKey: sid) {
            rememberFinished(push)
            if decline {
                if let active = session {
                    if owns(push, in: active) { _ = active.coordinator.calls.declinePushedCall(sid: sid) }
                } else {
                    pendingCallDeclines[sid] = push
                }
            }
            pushDeadlines.removeValue(forKey: sid)?.cancel()
        } else {
            session?.coordinator.calls.markFinished(sid: sid)
        }
    }
    #endif


    // MARK: - Lifecycle

    /// Restores a stored session or shows sign-in.
    func bootstrap() async {
        // A push may already have restored the session. The first scene
        // still loads providers; recreated windows share that work.
        guard !Self.isHostingTests, !hasBootstrapped, !isBootstrapping else { return }
        isBootstrapping = true
        defer { isBootstrapping = false }
        DecryptedFileStore.purge()
        await loadProviders()
        _ = await ensureSession()
        // A keychain that cannot be read yet (locked, or briefly not
        // available) is neither a session nor a sign-out. Ask again until it
        // answers; a cancelled wait leaves the next scene to start over.
        var delay = 1.0
        while session == nil, phase == .launching, storedCredential == .unavailable {
            do { try await Task.sleep(for: .seconds(delay)) } catch { return }
            delay = min(delay * 2, 5)
            _ = await ensureSession()
        }
        hasBootstrapped = true
    }

    /// What restoration restores: the selected account, or a credential a
    /// build without accounts kept for the sign-in server. That legacy item
    /// moves to the account it restores (with the account's unsent
    /// messages), so an upgrade signs nobody out.
    private enum Restorable: Equatable {
        case account(Account)
        case legacy(URL)
    }

    /// A server picked on the sign-in screen is never sent another
    /// server's credential.
    private var restorable: Restorable {
        if !isAddingAccount, let active = accounts.active, !active.needsSignIn, active.origin == server {
            return .account(active)
        }
        return .legacy(server)
    }

    private func credential(for restorable: Restorable) -> CredentialStore.SessionIDRead {
        switch restorable {
        case let .account(account): return CredentialStore.readSessionID(for: account.key)
        case let .legacy(server): return CredentialStore.readLegacySessionID(for: server)
        }
    }

    private var storedCredential: CredentialStore.SessionIDRead { credential(for: restorable) }

    /// Shares restoration between the UI and a push wake, without waiting
    /// for the sign-in provider list. An offline launch can try again.
    func ensureSession() async -> ActiveSession? {
        guard !Self.isHostingTests else { return nil }
        if let session { return session }
        guard phase == .launching || phase == .signedOut else { return nil }
        if let restoreTask { return await restoreTask.value }
        let generation = sessionGeneration
        let target = restorable
        let origin = server
        let client = client
        let task = Task { [weak self] in
            guard let self else { return nil as ActiveSession? }
            guard !Task.isCancelled, self.isCurrentRestore(generation, target) else { return self.session }
            let stored: String
            switch self.credential(for: target) {
            case .stored(let value):
                stored = value
            case .missing:
                // An account whose credential is gone signs in again.
                if case let .account(account) = target { self.accounts.setNeedsSignIn(account.key, true) }
                self.phase = .signedOut
                return self.session
            case .unavailable:
                return self.session
            }
            do {
                let restored = try await client.session(stored)
                guard !Task.isCancelled, self.isCurrentRestore(generation, target),
                      self.credential(for: target) == .stored(stored), self.session == nil
                else { return self.session }
                if let restored {
                    if let account = self.adopt(restored, on: origin, replacing: target) {
                        self.start(restored, as: account)
                    } else {
                        self.errorMessage = "The server returned an invalid account or connection address."
                        self.phase = .signedOut
                    }
                } else {
                    self.forget(target)
                    self.phase = .signedOut
                }
            } catch {
                guard !Task.isCancelled, self.isCurrentRestore(generation, target),
                      self.session == nil else { return self.session }
                // Keep an offline credential so the next push or Retry can restore it.
                self.errorMessage = error.localizedDescription
                if self.credential(for: target) != .unavailable { self.phase = .signedOut }
            }
            return self.session
        }
        restoreTask = task
        let active = await task.value
        if sessionGeneration == generation {
            restoreTask = nil
            #if os(iOS)
            // An offline credential must keep receiving pushes so a later
            // wake can retry restoration without opening a scene.
            if active == nil, storedCredential == .missing { setVoIPPushEnabled?(false) }
            #endif
        }
        return active
    }

    private func isCurrentRestore(_ generation: Int, _ target: Restorable) -> Bool {
        sessionGeneration == generation && restorable == target
    }

    /// The server rejected `target`'s credential: drop it, keeping the
    /// account (and its unsent messages) to sign in again.
    private func forget(_ target: Restorable) {
        switch target {
        case let .account(account):
            CredentialStore.remove(for: account.key)
            accounts.setNeedsSignIn(account.key, true)
        case let .legacy(server):
            CredentialStore.removeLegacy(for: server)
        }
    }

    /// Records the account `auth` is for and keeps its credential under it:
    /// copied first, registered second, the old item removed last, so an
    /// interrupted move is repeated rather than lost.
    private func adopt(_ auth: AuthSession, on origin: URL, replacing previous: Restorable?) -> Account? {
        guard let jid = ActiveSession.jid(of: auth) else { return nil }
        let signedIn = Account(origin: origin, jid: jid)
        if case let .account(old)? = previous, old.key == signedIn.key { return accounts[old.key] }
        guard CredentialStore.save(auth.sessionID, for: signedIn) else {
            // Nothing is moved or registered without its credential: the old
            // item stays and the next launch tries again. This session runs.
            if case .legacy? = previous { return signedIn }
            return accounts.upsertAndSelect(signedIn)
        }
        if case let .account(old)? = previous {
            // The credential now names another identity: it is that one's.
            accounts.remove(old.key)
            CredentialStore.remove(for: old.key)
        }
        let account = accounts.upsertAndSelect(signedIn)
        if case let .legacy(server)? = previous { CredentialStore.removeLegacy(for: server) }
        ServerSettings.save(origin)
        return account
    }

    private func fenceSessionRestore() {
        sessionGeneration += 1
        restoreTask?.cancel()
        restoreTask = nil
    }

    func sceneActivityChanged(isActive: Bool) {
        notifications.isAppActive = isActive
        if isActive {
            notifications.refreshAuthorizationStatus()
            userInput.appBecameActive()
        }
        guard let coordinator = session?.coordinator else { return }
        if isActive {
            coordinator.resume()
        }
        Task { await coordinator.setAppActive(isActive) }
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

    /// Whether the live session can be put aside for another account. A
    /// call would end with it, so not while one rings or is on.
    var canSwitchAccounts: Bool {
        session?.coordinator.calls.state.isLive != true
    }

    /// Shows `key`'s account: the live session ends, keeping its credential,
    /// unsent messages and push registration, and that account's session is
    /// restored. False when refused (an unknown account, or a call is on).
    @discardableResult
    func switchAccount(to key: AccountKey) async -> Bool {
        guard let account = accounts[key] else { return false }
        if let active = session {
            guard active.account.key != key else { return true }
            guard canSwitchAccounts else { return false }
        }
        isAddingAccount = false
        await endSession()
        accounts.select(key)
        await show(account)
        return true
    }

    /// Restores `account`, or asks it to sign in again.
    private func show(_ account: Account) async {
        errorMessage = nil
        if account.needsSignIn {
            await showSignIn(on: account.origin)
        } else {
            setServer(account.origin)
            phase = .launching
            _ = await ensureSession()
            // A credential found missing turns this into a sign-in.
            if phase == .signedOut, providersServer != server { await loadProviders() }
        }
    }

    /// Signs in to one more account. The live session is put aside as for a
    /// switch; Cancel brings it back.
    func beginAddAccount() async {
        guard canSwitchAccounts, !isAddingAccount else { return }
        await endSession()
        isAddingAccount = true
        errorMessage = nil
        await showSignIn(on: ServerSettings.current)
    }

    func cancelAddAccount() async {
        guard isAddingAccount else { return }
        fenceSessionRestore()
        cancelSignIn()
        isAddingAccount = false
        if let active = accounts.active { await show(active) }
    }

    // MARK: - Server

    /// Signs in to another domain: a typed domain, address or server URL is
    /// resolved through XEP-0156 discovery.
    func changeServer(to input: String) async {
        // Only the sign-in screen picks a server; a live account keeps its own.
        guard session == nil else { return }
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
        guard session == nil else { return }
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
            _ = await ensureSession()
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
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: UInt64(authorization.interval) * 1_000_000_000)
                guard let self, self.isCurrent(authorization) else { return }
                do {
                    let result = try await self.client.poll(authorization)
                    // Cancel, another provider or a server change may have
                    // happened during the request; commit nothing if so.
                    guard self.isCurrent(authorization) else { return }
                    guard case let .complete(sessionID) = result else { continue }
                    let restored = try await self.client.session(sessionID)
                    guard self.isCurrent(authorization) else { return }
                    guard let loaded = restored, let account = self.adopt(loaded, on: self.server, replacing: nil) else {
                        self.errorMessage = "The server did not return a session. Try again."
                        self.phase = .signedOut
                        return
                    }
                    self.start(loaded, as: account)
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

    // MARK: - Session

    private func start(_ auth: AuthSession, as account: Account) {
        guard let active = ActiveSession(auth: auth, account: account, preferences: preferences) else {
            errorMessage = "The server returned an invalid account or connection address."
            phase = .signedOut
            return
        }
        setServer(account.origin)
        isAddingAccount = false
        active.coordinator.onAlert = { [weak self] alert in
            guard let self else { return }
            self.notifications.post(alert, for: account, isVisible: self.isOnScreen(alert.conversation))
        }
        active.coordinator.onAuthenticationFailed = { [weak self, weak active] in
            // Only the live session may expire it; a late callback from a
            // session already ended must not sign the next one out.
            guard let self, let active else { return }
            Task { await self.expireSession(active) }
        }
        session = active
        phase = .signedIn
        #if os(iOS)
        transferFinishedCallPushes(to: active)
        setVoIPPushEnabled?(true)
        #endif
        followCalls(of: active)
        followConnection(of: active)
        active.coordinator.start()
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

    private func isOnScreen(_ conversation: ConversationID) -> Bool {
        notifications.isAppActive && session?.coordinator.unread.activeConversation == conversation
    }

    /// Signs the live account out of this device and shows the next one,
    /// or sign-in when it was the last.
    func signOut() async {
        guard let active = session else { return }
        let account = active.account
        fenceSessionRestore()
        #if os(iOS)
        setVoIPPushEnabled?(false)
        #endif
        let sessionID = active.auth.sessionID
        // Before its push registrations are forgotten: they say which
        // delivered pushes are this account's.
        await clearNotifications(of: account)
        let coordinator = active.coordinator
        await finishPendingPushRegistration?(coordinator)
        let owner = active.pushOwner
        for kind in PushTokenKind.allCases {
            for registration in PushRegistrationStore.pendingRetirements(for: owner, kind: kind) {
                if await coordinator.disablePush(registration) {
                    PushRegistrationStore.removePendingRetirement(registration, for: owner, kind: kind)
                }
            }
            if let registration = PushRegistrationStore.registration(for: owner, kind: kind),
               await coordinator.disablePush(registration) {
                PushRegistrationStore.forget(owner, kind: kind)
            }
        }
        await endSession(signingOut: true)
        try? await client.logout(sessionID)
        CredentialStore.remove(for: account.key)
        accounts.remove(account.key)
        if let next = accounts.active {
            await show(next)
        } else {
            notifications.clearAll()
            phase = .signedOut
        }
    }

    /// The server rejected the credential: forget it and ask again.
    /// Expires `expired` only if it is still the live session; checked
    /// here, not at the callback, so a session installed in between
    /// survives.
    private func expireSession(_ expired: ActiveSession) async {
        guard session === expired else { return }
        let account = expired.account
        await endSession()
        await clearNotifications(of: account)
        CredentialStore.remove(for: account.key)
        accounts.setNeedsSignIn(account.key, true)
        await showSignIn(on: account.origin)
        errorMessage = "Your session expired. Sign in again."
    }

    private func clearNotifications(of account: Account) async {
        let accounts = accounts
        await notifications.clear { accounts.resolve($0)?.key == account.key }
    }

    /// Only a sign-out deletes the account's unsent messages; an expired
    /// credential, a switch or adding an account keeps them for its next
    /// session. Delivered notifications stay: they are still the account's.
    private func endSession(signingOut: Bool = false) async {
        fenceSessionRestore()
        cancelSignIn()
        #if os(iOS)
        setVoIPPushEnabled?(false)
        systemCalls.sessionEnded()
        pendingCallPushes.removeAll()
        for task in pushDeadlines.values { task.cancel() }
        pushDeadlines.removeAll()
        pendingCallDeclines.removeAll()
        #endif
        guard let active = session else { return }
        await finishPendingPushRegistration?(active.coordinator)
        session = nil
        #if os(macOS)
        active.callFloating.close()
        #endif
        ringer.show(nil)
        #if os(iOS)
        systemCalls.update(state: .idle, isMediaConnected: false, isMuted: false, isDoNotDisturb: false)
        #endif
        pushRegistrationStatus = .waiting
        DecryptedFileStore.purge()
        await pdfAttachments.purge()
        if signingOut {
            await active.coordinator.signOut()
        } else {
            await active.coordinator.stop()
        }
        notifications.setBadge(0)
    }
}

/// A signed-in session: the account, its coordinator and navigation.
@MainActor
@Observable
final class ActiveSession {
    let auth: AuthSession
    let account: Account
    /// Where this account searches GIFs: its tenant's web app, else its server.
    let gifProxyOrigin: URL
    let coordinator: SessionCoordinator
    let navigation = NavigationModel()
    /// The media of this session's call; the call dock reads and drives it.
    let callMedia: LiveKitCallMediaController
    /// What the person chose on the stage of this session's call.
    let callStage: CallStageModel
    #if os(macOS)
    /// The window this session's call floats in while it is in Picture-in-Picture.
    let callFloating: CallFloatingWindow
    #endif

    /// Whose push registrations this session makes and answers.
    var pushOwner: PushRegistrationStore.Owner {
        PushRegistrationStore.Owner(server: account.origin, account: account.jid)
    }

    /// The bare JID a session is for.
    static func jid(of auth: AuthSession) -> BareJID? {
        BareJID(parsing: auth.jid) ?? JID(parsing: auth.jid)?.bare
    }

    init?(auth: AuthSession, account: Account, preferences: Preferences) {
        guard Self.jid(of: auth) == account.jid,
              let webSocket = AuthClient.xmppWebSocketURL(auth.xmppWebsocketURL, server: account.origin)
        else { return nil }
        let jid = account.jid
        let identity = AccountIdentity(jid: jid, nick: auth.username, resource: ServerSettings.resource)
        let config = WaddleConfig(
            serverUrl: webSocket.absoluteString,
            jid: jid.description,
            accessToken: auth.sessionID,
            resource: ServerSettings.resource,
            // The FFI never hands resume state back, so this app never
            // resumes. Asking the server to park the session would only make
            // it count messages as delivered to a stream nobody resumes and
            // skip the push for them.
            resumable: false
        )
        let outbox: any OutboxStore
        if let file = FileOutboxStore.applicationSupport(for: account) {
            outbox = file
        } else {
            outbox = InMemoryOutboxStore()
        }
        let callMedia = LiveKitCallMediaController()
        self.auth = auth
        self.account = account
        self.gifProxyOrigin = GifSearchRequest.proxyOrigin(advertised: auth.gifProxyOrigin, server: account.origin)
        self.callMedia = callMedia
        self.coordinator = SessionCoordinator(
            account: identity,
            port: FFIXmppPort(
                config: config, linkPreviewMediaOrigin: auth.linkPreviewMediaOrigin,
                followedSpaces: FileFollowedSpaceStorage.applicationSupport(for: account.key)),
            outboxStore: outbox,
            handlesCalls: true, callMedia: callMedia
        )
        coordinator.sendsReadReceipts = preferences.sendsReadReceipts
        coordinator.sendsChatStates = preferences.sendsChatStates
        callStage = CallStageModel(calls: coordinator.calls, media: callMedia)
        #if os(macOS)
        callFloating = CallFloatingWindow(session: coordinator, stage: callStage, media: callMedia)
        #endif
    }
}
