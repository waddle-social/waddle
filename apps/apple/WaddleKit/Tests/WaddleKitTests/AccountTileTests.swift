import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Account tile")
struct AccountTileTests {
    /// Two tenants served by one deployment share an HTTP host, so the
    /// host cannot tell them apart; the JID's domain can.
    @Test func anAccountIsLabelledByItsTenantNotItsServersHost() {
        let deployment = URL(string: "https://xmpp.waddle.social")!
        let first = Account(origin: deployment, jid: bare("ann@acme.example"))
        let second = Account(origin: deployment, jid: bare("ann@globex.example"))
        #expect(first.tenant == "acme.example")
        #expect(second.tenant == "globex.example")
    }
}

@Suite("Account tile status")
struct AccountTileStatusTests {
    private let account = Account(origin: URL(string: "https://a.example")!, jid: bare("ann@a.example"))

    private func status(
        _ connection: ConnectionStatus?, isPaused: Bool = false, needsSignIn: Bool = false
    ) -> AccountStatus {
        var account = account
        account.needsSignIn = needsSignIn
        return AccountTile(account: account, connection: connection, isPaused: isPaused, unread: 0, isSelected: false).status
    }

    @Test func followsTheAccountsConnection() {
        #expect(status(.online) == .connected)
        #expect(status(.connecting) == .connecting)
        #expect(status(.offline(retryAt: nil)) == .offline)
        // Not restored yet: nothing is connecting on its behalf.
        #expect(status(nil) == .offline)
    }

    @Test func aPausedAccountSaysSoWhateverItsLastConnectionWas() {
        #expect(status(nil, isPaused: true) == .paused)
        #expect(status(.offline(retryAt: nil), isPaused: true) == .paused)
    }

    /// As on the web: a refused account is not "paused", it has to act.
    @Test func anAccountThatMustSignInAgainSaysThatFirst() {
        #expect(status(nil, isPaused: true, needsSignIn: true) == .needsSignIn)
        #expect(status(.authenticationFailed) == .needsSignIn)
    }

    @Test func statusesReadAsOnAndroid() {
        #expect(AccountStatus.connected.title == "Connected")
        #expect(AccountStatus.connecting.title == "Connecting")
        #expect(AccountStatus.offline.title == "Offline")
        #expect(AccountStatus.paused.title == "Paused")
        #expect(AccountStatus.needsSignIn.title == "Sign in again")
    }

    @Test func carriesWhatARowShows() {
        let tile = AccountTile(account: account, connection: .online, isPaused: false, unread: 7, isSelected: true)
        #expect(tile.id == account.key)
        #expect(tile.label == "a.example")
        #expect(tile.jid == bare("ann@a.example"))
        #expect(tile.unread == 7)
        #expect(tile.isSelected)
    }
}
