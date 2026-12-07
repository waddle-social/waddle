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

    func testSignOutConfirmationIdentifiesTheAccount() {
        let tile = Self.tiles[2]
        let confirmation = AccountSignOutConfirmation(account: tile)
        XCTAssertEqual(confirmation.title, "Sign out of glacier.example?")
        XCTAssertTrue(confirmation.message.contains("ana@glacier.example"))
        XCTAssertTrue(confirmation.message.contains("Your other accounts stay signed in."))
    }

    func testSignOutConfirmationDistinguishesTheSameJIDOnTwoServers() {
        let account = Account(origin: URL(string: "https://another.example")!, jid: Self.tiles[0].jid)
        let tile = AccountTile(account: account, connection: nil, isPaused: false, unread: 0,
                               isSelected: false, server: account.serverName)
        let confirmation = AccountSignOutConfirmation(account: tile)
        XCTAssertTrue(confirmation.message.contains("ana@waddle.social"))
        XCTAssertTrue(confirmation.message.contains("another.example"))
    }

    /// The rail is part of the sidebar, which is Night in both themes.
    /// On iPad the sign-out controls are visible even without a pointer.
    func testRail() {
        let rail = AccountRailTiles(
            switcher: AccountSwitcher(tiles: Self.tiles), select: { _ in }, add: {}, signOut: { _ in })
            .background(Theme.Colors.bgRail)
            .environment(\.colorScheme, .dark)
        assertHuddleSnapshot(of: rail, width: AccountRail.width + 2 * Theme.Spacing.l)
    }

    #if os(macOS)
    func testAccountsSettings() async throws {
        let form = Form {
            AccountsSection(tiles: Self.tiles, select: { _ in }, add: {}, signOut: { _ in })
        }
        .huddleForm()
        try await assertScreenSnapshot(of: form, size: CGSize(width: 520, height: 400))
    }
    #endif

    func testOnlySavedAccountNeedsSignIn() async throws {
        let bar = SignInAccountsBar(accounts: [], expiredAccounts: [Self.tiles[3]], isAddingAccount: false)
        let signIn = SignInScreen(
            server: URL(string: "https://fjord.example")!,
            stage: .providers([AuthProvider(id: "github", kind: "oauth", displayName: "GitHub")]),
            errorMessage: "Your session expired. Sign in again."
        )
        .safeAreaInset(edge: .bottom) { bar }
        #if os(macOS)
        let size = CGSize(width: 760, height: 720)
        #else
        let size = CGSize.phone
        #endif
        try await assertScreenSnapshot(of: SampleSession().host(signIn), size: size)
    }

    #if os(iOS)
    func testAccountSheet() async throws {
        let sheet = AccountSheetContent {
            AccountsSection(tiles: Self.tiles, showsHeader: false, select: { _ in }, add: {}, signOut: { _ in })
        } close: {
        }
        try await assertScreenSnapshot(of: sheet, size: .phone)
    }
    #endif
}
