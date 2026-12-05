import Foundation

/// Which accounts stay connected. Up to `cap` do (the web's and Android's
/// `LIVE_ACCOUNT_CAP`); the rest are paused, signed in with no connection,
/// until one is shown.
public struct LiveAccountPlan: Equatable, Sendable {
    public static let cap = 5

    public let live: Set<AccountKey>
    public let paused: Set<AccountKey>

    public init(
        accounts: [Account], shown: AccountKey?, pinned: Set<AccountKey> = [], lastUsed: [AccountKey: Date],
        cap: Int = LiveAccountPlan.cap
    ) {
        // The shown account first, then any that must not be paused (a call
        // is on), then the most recently used.
        func rank(_ account: Account) -> Int {
            if account.key == shown { return 0 }
            return pinned.contains(account.key) ? 1 : 2
        }
        let ranked = accounts.filter { !$0.needsSignIn }.sorted { a, b in
            if rank(a) != rank(b) { return rank(a) < rank(b) }
            return (lastUsed[a.key] ?? a.addedAt) > (lastUsed[b.key] ?? b.addedAt)
        }
        live = Set(ranked.prefix(cap).map(\.key))
        paused = Set(ranked.dropFirst(cap).map(\.key))
    }
}
