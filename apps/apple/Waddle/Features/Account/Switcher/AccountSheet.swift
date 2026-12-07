import SwiftUI
import WaddleKit

/// The iPhone's account switcher, as Android's account sheet: every
/// account with its connection and what is unread there, tap one to show
/// it, "Add account" at the end.
struct AccountSheet: View {
    @Environment(AppState.self) private var app
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        AccountSheetContent {
            // Any row closes the sheet, as on Android: also the shown account's.
            AccountsSection(
                tiles: app.accountTiles, showsHeader: false,
                select: { key in
                    dismiss()
                    await app.switchAccount(to: key)
                },
                add: { Task { await app.beginAddAccount() } },
                signOut: { key in
                    // A different account goes away without closing the
                    // current sheet. Its selected account's sheet is dismissed.
                    if app.accounts.activeKey == key { dismiss() }
                    await app.signOut(key)
                },
                signingOutAccounts: app.signingOutAccounts)
        } close: {
            dismiss()
        }
    }
}

/// The sheet around its list of accounts.
struct AccountSheetContent<Accounts: View>: View {
    @ViewBuilder var accounts: Accounts
    let close: () -> Void

    var body: some View {
        NavigationStack {
            Form { accounts }
                .huddleForm()
                .navigationTitle("Accounts")
                #if os(iOS)
                .navigationBarTitleDisplayMode(.inline)
                #endif
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Done", action: close)
                    }
                }
        }
        .presentationDetents([.medium, .large])
    }
}

/// The shown account's tenant at the head of the iPhone's Home tab, as
/// Android's sidebar header: tap it for the account sheet.
struct AccountSwitcherButton: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation

    var body: some View {
        let tenant = session.account.jid.domain
        Button {
            navigation.sheet = .accounts
        } label: {
            HStack(spacing: Theme.Spacing.xs) {
                Text(tenant)
                    .huddleText(Theme.Typography.label)
                    .lineLimit(1)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .accessibilityHidden(true)
            }
            .foregroundStyle(Theme.Colors.fg)
        }
        .accessibilityLabel(Text(tenant))
        .accessibilityHint(Text("Switches account"))
    }
}
