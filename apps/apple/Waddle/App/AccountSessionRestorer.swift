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
        guard case let .stored(stored) = CredentialStore.readSessionID(for: key) else {
            if CredentialStore.readSessionID(for: key) == .unavailable {
                failures[key] = .keychainUnavailable
                return .unavailable
            }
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
        guard CredentialStore.readSessionID(for: key) == .stored(stored) else { return .unavailable }
        failures[key] = nil
        guard let auth else {
            // The server refused it.
            CredentialStore.remove(for: key)
            return .needsSignIn
        }
        // An answer for someone else, or with no usable connection address:
        // signing in again as this account replaces the credential.
        guard let session = ActiveSession(auth: auth, account: account, preferences: preferences) else {
            return .needsSignIn
        }
        return .live(session)
    }

    func forget(_ key: AccountKey) {
        failures[key] = nil
    }
}
