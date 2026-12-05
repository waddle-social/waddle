import Foundation
import WaddleKit

/// One topic's registrations for every account on the device: a registrar
/// per account, each registering with its own account's push service
/// through that account's session.
@MainActor
final class PushRegistrars {
    /// The accounts on the device and each one's session, as the app has them.
    struct Source {
        var accounts: @MainActor () -> [Account]
        var coordinator: @MainActor (AccountKey) -> SessionCoordinator?
    }

    /// Where one account's registrar finds its session.
    private final class Host: PushSessionHost {
        let account: Account
        private let coordinator: @MainActor (AccountKey) -> SessionCoordinator?

        init(account: Account, coordinator: @escaping @MainActor (AccountKey) -> SessionCoordinator?) {
            self.account = account
            self.coordinator = coordinator
        }

        var server: URL { account.origin }
        var pushCoordinator: SessionCoordinator? { coordinator(account.key) }
    }

    private let kind: PushTokenKind
    private let status: @MainActor (AccountKey, AppState.PushRegistrationStatus) -> Void
    private var source: Source?
    /// A registrar holds its host weakly, so each is kept here with it.
    private var registrars: [AccountKey: (host: Host, registrar: PushTokenRegistrar)] = [:]
    private var isEnabled = true
    /// The device's token for this topic, for an account that connects later.
    private var token: Data?
    /// Accounts that came online and wait for the device to repeat its token.
    private var awaitingToken: Set<AccountKey> = []

    init(
        kind: PushTokenKind,
        status: @escaping @MainActor (AccountKey, AppState.PushRegistrationStatus) -> Void = { _, _ in }
    ) {
        self.kind = kind
        self.status = status
    }

    func attach(_ source: Source) {
        self.source = source
    }

    func attach(_ appState: AppState) {
        attach(Source(
            accounts: { [weak appState] in appState?.accounts.accounts ?? [] },
            coordinator: { [weak appState] in appState?.coordinator(for: $0) }
        ))
    }

    func setEnabled(_ enabled: Bool) {
        isEnabled = enabled
        if !enabled { forgetToken() }
        for registrar in all() { registrar.setEnabled(enabled) }
    }

    private func forgetToken() {
        token = nil
        awaitingToken = []
    }

    /// Turns push off for this install: every account's registration of
    /// this topic is retired.
    func turnOff() {
        isEnabled = false
        forgetToken()
        for registrar in all() { registrar.turnOff() }
    }

    /// The device has a token. A new one goes to every account; one it
    /// only repeated goes to the accounts that asked since.
    func didRegister(deviceToken: Data) {
        guard isEnabled else { return }
        let isNew = deviceToken != token
        token = deviceToken
        let waiting = awaitingToken
        awaitingToken = []
        for (key, entry) in current() where isNew || waiting.contains(key) {
            entry.registrar.didRegister(deviceToken: deviceToken)
        }
    }

    /// `key`'s account came online: its registration is made, or renewed
    /// once the device repeats its token. `known` is the token when it can
    /// be read without asking (PushKit keeps it).
    func accountCameOnline(_ key: AccountKey, known: Data? = nil) {
        guard let registrar = current()[key]?.registrar else { return }
        if isEnabled, let known {
            token = known
            registrar.didRegister(deviceToken: known)
        } else if isEnabled {
            awaitingToken.insert(key)
        }
        registrar.startPendingRegistrationIfPossible()
    }

    func invalidate() {
        forgetToken()
        for registrar in all() { registrar.invalidate() }
    }

    func finishPendingRegistration(for coordinator: SessionCoordinator) async {
        for entry in registrars.values { await entry.registrar.finishPendingRegistration(for: coordinator) }
    }

    private func all() -> [PushTokenRegistrar] {
        current().values.map(\.registrar)
    }

    /// A registrar per account on the device, made on first use; an account
    /// that is gone takes its registrar with it.
    private func current() -> [AccountKey: (host: Host, registrar: PushTokenRegistrar)] {
        guard let source else { return [:] }
        let accounts = source.accounts()
        let keys = Set(accounts.map(\.key))
        for key in registrars.keys where !keys.contains(key) { registrars[key] = nil }
        for account in accounts where registrars[account.key] == nil {
            let key = account.key
            let registrar = PushTokenRegistrar(kind: kind) { [status] in status(key, $0) }
            let host = Host(account: account, coordinator: source.coordinator)
            if !isEnabled { registrar.setEnabled(false) }
            registrar.attach(host)
            if isEnabled, let token { registrar.didRegister(deviceToken: token) }
            registrars[key] = (host, registrar)
        }
        return registrars
    }
}
