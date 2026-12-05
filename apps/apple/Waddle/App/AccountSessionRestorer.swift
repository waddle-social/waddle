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
        let source = credentialSource(of: account)
        switch source.read {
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
        guard credentialSource(of: account) == source else { return .unavailable }
        failures[key] = nil
        guard let auth else {
            // The server refused it.
            // Only the item it came from: another account on this server
            // may still depend on the other one.
            if source.isLegacy {
                CredentialStore.removeLegacy(for: account.origin)
            } else {
                CredentialStore.remove(for: key)
            }
            return .needsSignIn
        }
        // An answer for someone else, or with no usable connection address:
        // signing in again as this account replaces the credential.
        guard let session = ActiveSession(auth: auth, account: account, preferences: preferences) else {
            return .needsSignIn
        }
        // It is this account's, proven by the session it gave: move it.
        if source.isLegacy, CredentialStore.save(stored, for: account) {
            CredentialStore.removeLegacy(for: account.origin)
        }
        return .live(session)
    }

    /// Where an account's credential was read from.
    private struct CredentialSource: Equatable {
        let read: CredentialStore.SessionIDRead
        /// The item a build without accounts kept under the server.
        let isLegacy: Bool
    }

    /// The account's own credential. An account registered from a build
    /// without accounts whose credential could not be moved under its key
    /// still has it under its server, and keeps it until the move works.
    private func credentialSource(of account: Account) -> CredentialSource {
        let own = CredentialStore.readSessionID(for: account.key)
        guard own == .missing else { return CredentialSource(read: own, isLegacy: false) }
        return CredentialSource(read: CredentialStore.readLegacySessionID(for: account.origin), isLegacy: true)
    }

    func forget(_ key: AccountKey) {
        failures[key] = nil
    }
}
