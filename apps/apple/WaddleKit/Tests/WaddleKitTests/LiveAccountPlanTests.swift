import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

private func account(_ name: String, at seconds: TimeInterval = 0, needsSignIn: Bool = false) -> Account {
    Account(
        origin: URL(string: "https://\(name).example")!, jid: bare("me@\(name).example"),
        addedAt: date(seconds), needsSignIn: needsSignIn)
}

@Suite("Live account plan")
struct LiveAccountPlanTests {
    @Test func everyAccountIsLiveUpToTheCap() {
        let accounts = ["a", "b", "c"].map { account($0) }
        let plan = LiveAccountPlan(accounts: accounts, shown: accounts[0].key, lastUsed: [:])
        #expect(plan.live == Set(accounts.map(\.key)))
        #expect(plan.paused.isEmpty)
    }

    /// The web's `rebalance()`: the shown account first, then the most
    /// recently used.
    @Test func overTheCapTheLeastRecentlyUsedArePausedButNeverTheShownOne() {
        let accounts = ["a", "b", "c", "d"].map { account($0) }
        let keys = accounts.map(\.key)
        let lastUsed = [keys[0]: date(10), keys[1]: date(40), keys[2]: date(30), keys[3]: date(20)]
        let plan = LiveAccountPlan(accounts: accounts, shown: keys[0], lastUsed: lastUsed, cap: 2)
        #expect(plan.live == [keys[0], keys[1]])
        #expect(plan.paused == [keys[2], keys[3]])
    }

    /// An account that must sign in again has nothing to connect with: it
    /// takes no place among the live ones and is not paused either.
    @Test func anAccountThatMustSignInAgainIsNeitherLiveNorPaused() {
        let expired = account("a", needsSignIn: true)
        let others = [account("b"), account("c")]
        let plan = LiveAccountPlan(accounts: [expired] + others, shown: expired.key, lastUsed: [:], cap: 2)
        #expect(plan.live == Set(others.map(\.key)))
        #expect(plan.paused.isEmpty)
    }

    /// An account not used since launch ranks by when it was added.
    @Test func anAccountNeverUsedRanksByWhenItWasAdded() {
        let old = account("a", at: 10)
        let new = account("b", at: 20)
        let shown = account("c", at: 0)
        let plan = LiveAccountPlan(accounts: [old, new, shown], shown: shown.key, lastUsed: [:], cap: 2)
        #expect(plan.live == [shown.key, new.key])
        #expect(plan.paused == [old.key])
    }

    /// A call would end with its connection, so the account it is on is
    /// kept however long ago it was used.
    @Test func aPinnedAccountIsKeptAheadOfMoreRecentlyUsedOnes() {
        let accounts = ["a", "b", "c"].map { account($0) }
        let keys = accounts.map(\.key)
        let lastUsed = [keys[0]: date(30), keys[1]: date(20), keys[2]: date(10)]
        let plan = LiveAccountPlan(accounts: accounts, shown: keys[0], pinned: [keys[2]], lastUsed: lastUsed, cap: 2)
        #expect(plan.live == [keys[0], keys[2]])
        #expect(plan.paused == [keys[1]])
    }
}
