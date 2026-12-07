import SwiftUI
import WaddleKit

/// The accounts on this device down the leading edge of the sidebar, as the
/// web's account rail: a tile per account with its tenant's letter, an
/// outline on the one shown, its connection and what is unread there, then
/// a tile that adds another.
struct AccountRail: View {
    let switcher: AccountSwitcher
    let select: (AccountKey) -> Void
    let add: () -> Void
    let signOut: (AccountKey) async -> Void
    var signingOutAccounts: Set<AccountKey> = []

    static let width: CGFloat = 64
    fileprivate static let tile: CGFloat = 44

    var body: some View {
        ScrollView(showsIndicators: false) {
            AccountRailTiles(
                switcher: switcher, select: select, add: add,
                signOut: signOut, signingOutAccounts: signingOutAccounts)
        }
        .frame(width: Self.width)
        .background(Theme.Colors.bgRail)
        .overlay(alignment: .trailing) {
            Rectangle()
                .fill(Theme.Colors.borderSoft)
                .frame(width: WaddleTokens.BorderWidth.hair)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(Text("Accounts"))
    }
}

/// The rail's column of tiles, without the scrolling around it.
struct AccountRailTiles: View {
    let switcher: AccountSwitcher
    let select: (AccountKey) -> Void
    let add: () -> Void
    let signOut: (AccountKey) async -> Void
    var signingOutAccounts: Set<AccountKey> = []

    var body: some View {
        VStack(spacing: Theme.Spacing.s) {
            ForEach(switcher.tiles) { tile in
                AccountRailTile(
                    tile: tile, shortcut: switcher.shortcut(for: tile.id),
                    isSigningOut: signingOutAccounts.contains(tile.id),
                    action: { select(tile.id) }, signOut: signOut)
            }
            AddAccountTile(action: add)
        }
        .padding(.vertical, Theme.Spacing.m)
        .frame(width: AccountRail.width)
    }
}

/// The rail for the app's own accounts, from two accounts on.
struct SidebarAccountRail: View {
    @Environment(AppState.self) private var app

    var body: some View {
        let switcher = AccountSwitcher(tiles: app.accountTiles)
        if switcher.showsRail {
            AccountRail(
                switcher: switcher,
                select: { key in Task { await app.switchAccount(to: key) } },
                add: { Task { await app.beginAddAccount() } },
                signOut: { await app.signOut($0) },
                signingOutAccounts: app.signingOutAccounts)
        }
    }
}

private struct AccountRailTile: View {
    let tile: AccountTile
    let shortcut: Int?
    let isSigningOut: Bool
    let action: () -> Void
    let signOut: (AccountKey) async -> Void
    @State private var isHovered = false
    @State private var confirming: AccountSignOutConfirmation?
    @FocusState private var focused: FocusedControl?

    private enum FocusedControl: Hashable { case select, signOut }
    private var signOutTitle: String { "Sign out of \(tile.identityLabel)" }

    var body: some View {
        ZStack(alignment: .bottomLeading) {
            Button(action: action) {
                letter
                    .overlay(alignment: .bottomTrailing) { dot }
                    .overlay(alignment: .topTrailing) { badge }
                    .opacity(isDimmed ? 0.65 : 1)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .focused($focused, equals: .select)
            .help(help)
            .accessibilityLabel(Text(tile.spokenSummary + (tile.server.map { ", \($0)" } ?? "")))
            .accessibilityAddTraits(tile.isSelected ? .isSelected : [])
            .accessibilityHint(Text(tile.isSelected ? "" : "Shows this account"))
            .accessibilityAction(named: Text(signOutTitle), confirm)
            // A full-sized touch target for this action on iPad.
            .contextMenu {
                Button("Sign out", systemImage: "rectangle.portrait.and.arrow.right", role: .destructive, action: confirm)
            }
            signOutButton
        }
        .onHover { isHovered = $0 }
        .disabled(isSigningOut)
        .confirmAccountSignOut($confirming, signOut: signOut)
    }

    private func confirm() {
        confirming = AccountSignOutConfirmation(account: tile)
    }

    private var showsSignOut: Bool {
        #if os(macOS)
        isHovered || focused != nil
        #else
        true
        #endif
    }

    private var signOutButton: some View {
        Button(action: confirm) {
            Image(systemName: "rectangle.portrait.and.arrow.right")
                .font(.system(size: 10, weight: .medium))
                .foregroundStyle(Theme.Colors.dangerText)
                .frame(width: 20, height: 20)
                .background(Circle().fill(Theme.Colors.surface))
                .overlay(Circle().strokeBorder(Theme.Colors.borderStrong, lineWidth: WaddleTokens.BorderWidth.hair))
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .focused($focused, equals: .signOut)
        .help(signOutTitle)
        .accessibilityLabel(Text(signOutTitle))
        .opacity(showsSignOut && !isSigningOut ? 1 : 0)
        .allowsHitTesting(showsSignOut)
        .accessibilityHidden(!showsSignOut)
        .offset(x: -4, y: 4)
    }

    private var letter: some View {
        Group {
            if isSigningOut {
                ProgressView().controlSize(.small)
            } else {
                Text(tile.initial)
                    .huddleText(Theme.Typography.title)
                    .foregroundStyle(tile.status == .needsSignIn ? Theme.Colors.warningText : Theme.Colors.fg)
            }
        }
        .frame(width: AccountRail.tile, height: AccountRail.tile)
        .background(shape.fill(Theme.Colors.surface))
        .overlay(shape.fill(isHovered ? Theme.State.hover : Color.clear))
        .overlay(shape.strokeBorder(outline, lineWidth: WaddleTokens.BorderWidth.strong))
    }

    private var dot: some View {
        Circle()
            .fill(tile.status.dotColor)
            .frame(width: 12, height: 12)
            .overlay(Circle().strokeBorder(Theme.Colors.bgRail, lineWidth: WaddleTokens.BorderWidth.strong))
            .offset(x: 2, y: 2)
    }

    @ViewBuilder
    private var badge: some View {
        if tile.unread > 0 {
            Text(tile.unread > 99 ? "99+" : "\(tile.unread)")
                .huddleText(Theme.Typography.badge)
                .monospacedDigit()
                .foregroundStyle(Theme.Colors.dangerFg)
                .padding(.horizontal, Theme.Spacing.xs)
                .frame(minWidth: 18, minHeight: 18)
                .background(Capsule().fill(Theme.Colors.danger))
                .offset(x: 6, y: -6)
        }
    }

    private var shape: RoundedRectangle {
        RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous)
    }

    private var outline: Color {
        if tile.status == .needsSignIn { return Theme.Colors.warning }
        return tile.isSelected ? Theme.Colors.action : .clear
    }

    /// An account with no connection steps back, as on the web.
    private var isDimmed: Bool {
        tile.status == .paused || tile.status == .offline
    }

    private var help: String {
        // The dot's colour is not the only word on the connection.
        let name = "\(tile.label) · \(tile.status.title)"
        return shortcut.map { "\(name) (⌘\($0))" } ?? name
    }
}

private struct AddAccountTile: View {
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: action) {
            Image(systemName: "plus")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(Theme.Colors.fgMuted)
                .frame(width: AccountRail.tile, height: AccountRail.tile)
                .background(shape.fill(isHovered ? Theme.State.hover : Color.clear))
                .overlay(shape.strokeBorder(Theme.Colors.borderStrong, style: StrokeStyle(lineWidth: WaddleTokens.BorderWidth.hair, dash: [4, 3])))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { isHovered = $0 }
        .help("Add account")
        .accessibilityLabel(Text("Add account"))
    }

    private var shape: RoundedRectangle {
        RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous)
    }
}
