import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

/// The account switcher in the shell: the rail of Mac and iPad (Web
/// `AccountRail`) and the iPhone's account sheet (Android `AccountSheet`).
@MainActor
final class AccountSwitcherSnapshotTests: XCTestCase {
    /// Four accounts in every state a tile shows: the one shown with
    /// something unread, one connecting, one paused, and one that must sign
    /// in again with more unread than a badge counts.
    private static let tiles: [AccountTile] = [
        tile("ana@waddle.social", connection: .online, unread: 3, isSelected: true),
        tile("ana@polar.example", connection: .connecting),
        tile("ana@glacier.example", isPaused: true),
        tile("ana@fjord.example", unread: 120, needsSignIn: true),
    ]

    private static func tile(
        _ address: String, connection: ConnectionStatus? = nil, isPaused: Bool = false, unread: Int = 0,
        isSelected: Bool = false, needsSignIn: Bool = false
    ) -> AccountTile {
        let jid = BareJID(parsing: address)!
        var components = URLComponents()
        components.scheme = "https"
        components.host = jid.domain
        var account = Account(origin: components.url!, jid: jid)
        account.needsSignIn = needsSignIn
        return AccountTile(account: account, connection: connection, isPaused: isPaused, unread: unread, isSelected: isSelected)
    }

    #if os(macOS)
    /// The rail is part of the sidebar, which is Night in both themes.
    func testRail() {
        let rail = AccountRailTiles(switcher: AccountSwitcher(tiles: Self.tiles), select: { _ in }, add: {})
            .background(Theme.Colors.bgRail)
            .environment(\.colorScheme, .dark)
        assertHuddleSnapshot(of: rail, width: AccountRail.width + 2 * Theme.Spacing.l)
    }
    #endif

    #if os(iOS)
    func testAccountSheet() async throws {
        let sheet = AccountSheetContent {
            AccountsSection(tiles: Self.tiles, showsHeader: false, select: { _ in }, add: {})
        } close: {
        }
        try await assertScreenSnapshot(of: sheet, size: .phone)
    }
    #endif
}
