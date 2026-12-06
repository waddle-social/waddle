import SwiftUI
import WaddleKit

/// Every account on this device, as Android's account sheet and the web's
/// account rail list them: the same person can be `rawkode@waddle.social`
/// on one server and `rawkode@rawkode.chat` on another. Each shows its
/// tenant, whether it is connected and what is unread there. Tap one to
/// show it, or add another; the others stay connected.
struct AccountsSection: View {
    let tiles: [AccountTile]
    var canSwitch = true
    var showsHeader = true
    let select: (AccountKey) async -> Void
    let add: () -> Void
    @State private var switching: AccountKey?

    var body: some View {
        Section {
            ForEach(tiles) { tile in
                AccountTileRow(tile: tile, isSwitching: switching == tile.id) {
                    switchTo(tile)
                }
                .disabled(!canSwitch || switching != nil)
            }
            FormActionButton(title: "Add account", symbol: "person.crop.circle.badge.plus", action: add)
                .disabled(switching != nil)
        } header: {
            if showsHeader { FormSectionHeader("Accounts") }
        } footer: {
            if !canSwitch {
                FormSectionFooter("End the call to switch accounts.")
            }
        }
    }

    private func switchTo(_ tile: AccountTile) {
        // The shown account is chosen too: a sheet closes on it.
        if !tile.isSelected { switching = tile.id }
        Task {
            await select(tile.id)
            switching = nil
        }
    }
}

extension AccountsSection {
    /// The app's own accounts.
    init(app: AppState, showsHeader: Bool = true) {
        self.init(
            tiles: app.accountTiles, canSwitch: app.canSwitchAccounts, showsHeader: showsHeader,
            select: { await app.switchAccount(to: $0) },
            add: { Task { await app.beginAddAccount() } })
    }
}

/// An account in a list: its address, its tenant and connection, what is
/// unread there, and whether it is the one shown.
struct AccountTileRow: View {
    let tile: AccountTile
    var isSwitching = false
    let select: () -> Void

    var body: some View {
        Button(action: select) {
            HStack(spacing: Theme.Spacing.m) {
                AvatarView(name: tile.jid.localpart ?? tile.jid.domain, size: Theme.Size.memberAvatar)
                    .overlay(alignment: .bottomTrailing) {
                        Circle()
                            .fill(tile.status.dotColor)
                            .frame(width: Theme.Spacing.s, height: Theme.Spacing.s)
                            .overlay(Circle().stroke(Theme.Colors.bg, lineWidth: 2))
                            .accessibilityHidden(true)
                    }
                VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                    Text(tile.jid.description)
                        .huddleText(Theme.Typography.label)
                        .foregroundStyle(Theme.Colors.fg)
                    Text(([tile.label] + (tile.server.map { [$0] } ?? []) + [tile.status.title]).joined(separator: " · "))
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(tile.status == .needsSignIn ? Theme.Colors.warningText : Theme.Colors.fgMuted)
                }
                Spacer(minLength: Theme.Spacing.s)
                if tile.unread > 0 {
                    UnreadBadge(count: tile.unread)
                }
                if isSwitching {
                    ProgressView().controlSize(.small)
                } else if tile.isSelected {
                    Image(systemName: "checkmark")
                        .huddleText(Theme.Typography.label)
                        .foregroundStyle(Theme.Colors.action)
                        .accessibilityHidden(true)
                }
            }
            .frame(maxWidth: .infinity, minHeight: Theme.Size.formRow, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(tile.isSelected ? .isSelected : [])
        .accessibilityHint(Text(tile.isSelected ? "" : "Shows this account"))
    }
}

extension AccountStatus {
    /// The web rail's dot: green connected, amber connecting, red when the
    /// account must sign in again, muted otherwise.
    var dotColor: Color {
        switch self {
        case .connected: Theme.Colors.success
        case .connecting: Theme.Colors.warning
        case .needsSignIn: Theme.Colors.danger
        case .offline, .paused: Theme.Colors.fgMuted
        }
    }
}
