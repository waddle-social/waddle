import SwiftUI
import WaddleKit

/// Every account on this device, as Android's account switcher lists
/// them: the same person can be `rawkode@waddle.social` on one server and
/// `rawkode@rawkode.chat` on another. Tap one to switch to it, or add
/// another. Only the shown account is connected.
struct SettingsAccountsSection: View {
    let app: AppState
    @State private var switching: AccountKey?

    var body: some View {
        Section {
            ForEach(app.accounts.accounts) { account in
                SettingsAccountSwitchRow(
                    account: account,
                    isCurrent: account.key == app.session?.account.key,
                    isSwitching: switching == account.key
                ) {
                    switchTo(account.key)
                }
                .disabled(!app.canSwitchAccounts || switching != nil)
            }
            FormActionButton(title: "Add account", symbol: "person.crop.circle.badge.plus") {
                Task { await app.beginAddAccount() }
            }
            .disabled(!app.canSwitchAccounts || switching != nil)
        } header: {
            FormSectionHeader("Accounts")
        } footer: {
            if !app.canSwitchAccounts {
                FormSectionFooter("End the call to switch accounts.")
            }
        }
    }

    private func switchTo(_ key: AccountKey) {
        guard key != app.session?.account.key else { return }
        switching = key
        Task {
            await app.switchAccount(to: key)
            switching = nil
        }
    }
}

/// An account: its address, its server, and whether it is the one shown
/// or must sign in again.
private struct SettingsAccountSwitchRow: View {
    let account: Account
    let isCurrent: Bool
    let isSwitching: Bool
    let select: () -> Void

    var body: some View {
        Button(action: select) {
            HStack(spacing: Theme.Spacing.m) {
                AvatarView(name: account.jid.localpart ?? account.jid.domain, size: Theme.Size.memberAvatar)
                VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                    Text(account.jid.description)
                        .huddleText(Theme.Typography.label)
                        .foregroundStyle(Theme.Colors.fg)
                    Text(account.needsSignIn ? "\(account.serverName) · Sign in again" : account.serverName)
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                }
                Spacer(minLength: Theme.Spacing.s)
                if isSwitching {
                    ProgressView().controlSize(.small)
                } else if isCurrent {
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
        .accessibilityAddTraits(isCurrent ? .isSelected : [])
        .accessibilityHint(Text(isCurrent ? "" : "Switches to this account"))
    }
}
