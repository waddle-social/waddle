import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Account switcher")
struct AccountSwitcherTests {
    private func tile(
        _ jid: String, connection: ConnectionStatus? = .online, unread: Int = 0, isSelected: Bool = false
    ) -> AccountTile {
        let jid = bare(jid)
        var components = URLComponents()
        components.scheme = "https"
        components.host = jid.domain
        let account = Account(origin: components.url!, jid: jid)
        return AccountTile(account: account, connection: connection, isPaused: false, unread: unread, isSelected: isSelected)
    }

    /// As the web's rail: one account adds another from its account menu.
    @Test func theRailIsShownFromTwoAccountsOn() {
        #expect(!AccountSwitcher(tiles: []).showsRail)
        #expect(!AccountSwitcher(tiles: [tile("ann@a.example")]).showsRail)
        #expect(AccountSwitcher(tiles: [tile("ann@a.example"), tile("ann@b.example")]).showsRail)
    }

    /// The web's Alt+Shift+1..9: the nth account, and no more than nine.
    @Test func theFirstNineAccountsHaveAShortcutInOrder() {
        let tiles = (1...11).map { tile("ann@t\($0).example") }
        let switcher = AccountSwitcher(tiles: tiles)
        #expect(switcher.shortcuts.map(\.number) == Array(1...9))
        #expect(switcher.shortcuts.map(\.tile.id) == tiles.prefix(9).map(\.id))
        #expect(switcher.shortcut(for: tiles[2].id) == 3)
        #expect(switcher.shortcut(for: tiles[9].id) == nil)
    }

    /// A tile is a letter, so it is the tenant's: two accounts of one
    /// person on two tenants must not look the same.
    @Test func aTileShowsItsTenantsFirstLetter() {
        #expect(tile("ann@acme.example").initial == "A")
        #expect(tile("ann@éclair.example").initial == "É")
    }

    /// What the web's rail tells a screen reader: tenant, address,
    /// connection, and what is unread there.
    @Test func aTileIsSpokenAsTenantAddressStatusAndUnread() {
        #expect(tile("ann@acme.example").spokenSummary == "acme.example, ann@acme.example, Connected")
        #expect(
            tile("ann@acme.example", connection: .offline(retryAt: nil), unread: 3).spokenSummary
                == "acme.example, ann@acme.example, Offline, 3 unread")
    }
}
