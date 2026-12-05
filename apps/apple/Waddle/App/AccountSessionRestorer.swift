import Foundation
import WaddleKit

/// Turns an account's stored credential back into a session: asks the
/// account's own server whether the credential still stands, and builds
/// the session if it does. A credential is only ever sent to the origin
/// of the account it belongs to.
@MainActor
final class AccountSessionRestorer {
    /// Why an account has no session yet although it may still get one.
    enum Failure: Equatable {
        /// The server could not be asked; the message is the error's.
        case unreachable(String)
        /// The keychain cannot be read yet (locked, or briefly not there).
        case keychainUnavailable
    }

    private let preferences: Preferences
    /// The last failure per account, cleared when one is restored or refused.
    private(set) var failures: [AccountKey: Failure] = [:]

    init(preferences: Preferences) {
        self.preferences = preferences
    }

    func restore(_ account: Account) async -> AccountRestoration<ActiveSession> {
        let key = account.key
        let stored: String
        switch credential(of: account) {
        case .stored(let value):
            stored = value
        case .unavailable:
            failures[key] = .keychainUnavailable
            return .unavailable
        case .missing:
            failures[key] = nil
            return .needsSignIn
        }
        let auth: AuthSession?
        do {
            auth = try await AuthClient(baseURL: account.origin).session(stored)
        } catch {
            // Offline: the credential stays for the next try.
            failures[key] = .unreachable(error.localizedDescription)
            return .unavailable
        }
        // A sign-in or sign-out meanwhile made this answer about an old credential.
        guard credential(of: account) == .stored(stored) else { return .unavailable }
        failures[key] = nil
        guard let auth else {
            // The server refused it.
            CredentialStore.remove(for: key)
            CredentialStore.removeLegacy(for: account.origin)
            return .needsSignIn
        }
        // An answer for someone else, or with no usable connection address:
        // signing in again as this account replaces the credential.
        guard let session = ActiveSession(auth: auth, account: account, preferences: preferences) else {
            return .needsSignIn
        }
        adoptLegacyCredential(stored, for: account)
        return .live(session)
    }

    /// The account's credential. An account registered from a build without
    /// accounts whose credential could not be moved under its key then
    /// still has it under its server, and keeps it until the move works.
    private func credential(of account: Account) -> CredentialStore.SessionIDRead {
        let own = CredentialStore.readSessionID(for: account.key)
        guard own == .missing else { return own }
        return CredentialStore.readLegacySessionID(for: account.origin)
    }

    private func adoptLegacyCredential(_ stored: String, for account: Account) {
        guard CredentialStore.readSessionID(for: account.key) == .missing,
              CredentialStore.save(stored, for: account)
        else { return }
        CredentialStore.removeLegacy(for: account.origin)
    }

    func forget(_ key: AccountKey) {
        failures[key] = nil
    }
}
