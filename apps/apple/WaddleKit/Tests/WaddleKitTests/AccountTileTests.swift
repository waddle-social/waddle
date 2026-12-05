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

@Suite("Account tiles")
struct AccountTilesTests {
    private let waddle = URL(string: "https://xmpp.waddle.social")!
    private let other = URL(string: "https://other.example:8443")!

    private func tiles(_ registry: AccountRegistry, _ runtime: AccountTile.Runtime = .init()) -> [AccountTile] {
        AccountTile.tiles(in: registry) { _ in runtime }
    }

    @Test func oneTilePerAccountInTheOrderAddedWithTheShownOneSelected() {
        var registry = AccountRegistry()
        let a = registry.upsertAndSelect(Account(origin: waddle, jid: bare("ann@a.example")))
        let b = registry.upsertAndSelect(Account(origin: waddle, jid: bare("ann@b.example")))
        let all = tiles(registry, .init(connection: .online, unread: 3))
        #expect(all.map(\.id) == [a.key, b.key])
        #expect(all.map(\.isSelected) == [false, true])
        #expect(all.map(\.unread) == [3, 3])
        #expect(all.map(\.server) == [nil, nil])
    }

    /// The web shows "connecting" from the moment an account's client starts.
    @Test func anAccountBeingRestoredIsConnecting() {
        var registry = AccountRegistry()
        registry.upsertAndSelect(Account(origin: waddle, jid: bare("ann@a.example")))
        #expect(tiles(registry, .init(isRestoring: true)).first?.status == .connecting)
        #expect(tiles(registry).first?.status == .offline)
    }

    /// The tenant cannot tell these apart, so their servers are named too.
    @Test func theSameJIDOnTwoServersAlsoNamesEachServer() {
        var registry = AccountRegistry()
        registry.upsertAndSelect(Account(origin: waddle, jid: bare("ann@a.example")))
        registry.upsertAndSelect(Account(origin: other, jid: bare("ann@a.example")))
        registry.upsertAndSelect(Account(origin: waddle, jid: bare("bob@a.example")))
        #expect(tiles(registry).map(\.server) == ["xmpp.waddle.social", "other.example:8443", nil])
    }
}

@Suite("Alert identity across accounts")
struct AlertIdentityTests {
    private let first = AccountKey(origin: URL(string: "https://a.example")!, jid: bare("ann@a.example"))
    private let second = AccountKey(origin: URL(string: "https://b.example")!, jid: bare("ann@b.example"))

    private func alert(id: String) -> IncomingAlert {
        IncomingAlert(
            conversation: .room(bare("ice@rooms.a.example")), conversationTitle: "ice", senderName: "Bob",
            body: "hi", messageID: "row", notificationID: id, mentionsMe: false)
    }

    /// The server's push for the message collapses on the same id, so the
    /// push and the app's own alert replace each other.
    @Test func anAlertKeepsTheIdItsPushCollapsesOn() {
        #expect(alert(id: "stanza-1").requestIdentifier(for: first, sharedWithAnotherAccount: false) == "stanza-1")
    }

    /// Two accounts in one room are told of the same message: each keeps
    /// its own notification, so Reply and Mark as Read act as the right one.
    @Test func twoAccountsInOneRoomDoNotReplaceEachOthersAlert() {
        let one = alert(id: "stanza-1").requestIdentifier(for: first, sharedWithAnotherAccount: true)
        let other = alert(id: "stanza-1").requestIdentifier(for: second, sharedWithAnotherAccount: true)
        #expect(one != other)
        #expect(one == "\(first.rawValue):stanza-1")
    }
}
