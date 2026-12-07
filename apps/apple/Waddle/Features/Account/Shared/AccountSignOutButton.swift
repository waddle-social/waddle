import SwiftUI
import WaddleKit

/// Destructive logout with a confirmation step.
struct AccountSignOutButton: View {
    @Environment(AppState.self) private var app
    @State private var confirming: AccountSignOutConfirmation?

    var body: some View {
        let account = app.accountTiles.first { $0.isSelected }
        let isSigningOut = account.map { app.signingOutAccounts.contains($0.id) } ?? false
        FormActionButton(title: "Log out", symbol: "rectangle.portrait.and.arrow.right", isDestructive: true) {
            if let account { confirming = AccountSignOutConfirmation(account: account) }
        } trailing: {
            if isSigningOut {
                ProgressView().controlSize(.small)
            }
        }
        .disabled(isSigningOut)
        .confirmAccountSignOut($confirming) { key in await app.signOut(key) }
    }
}

/// Capture the exact account when the action opens, not the account shown
/// by the time the person confirms. The server distinguishes duplicate JIDs.
struct AccountSignOutConfirmation {
    let account: AccountTile

    var title: String { "Sign out of \(account.label)?" }

    var message: String {
        "\(account.identityLabel) will be signed out on this device. Unsent messages for this account will be removed. Your other accounts stay signed in."
    }
}

extension AccountTile {
    /// Names the identity and, when its JID is ambiguous, its server.
    var identityLabel: String {
        jid.description + (server.map { " on \($0)" } ?? "")
    }
}

extension View {
    /// The same named destructive confirmation on every account surface.
    func confirmAccountSignOut(
        _ confirmation: Binding<AccountSignOutConfirmation?>,
        signOut: @escaping (AccountKey) async -> Void
    ) -> some View {
        confirmationDialog(
            confirmation.wrappedValue?.title ?? "",
            isPresented: Binding {
                confirmation.wrappedValue != nil
            } set: { presented in
                if !presented { confirmation.wrappedValue = nil }
            },
            titleVisibility: .visible,
            presenting: confirmation.wrappedValue
        ) { target in
            Button("Sign out", role: .destructive) {
                Task { await signOut(target.account.id) }
            }
            Button("Cancel", role: .cancel) {}
        } message: { target in
            Text(target.message)
        }
    }
}
