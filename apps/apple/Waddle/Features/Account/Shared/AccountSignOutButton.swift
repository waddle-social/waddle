import SwiftUI

/// Destructive logout with a confirmation step.
struct AccountSignOutButton: View {
    @Environment(AppState.self) private var app
    @State private var isConfirming = false
    @State private var isSigningOut = false

    var body: some View {
        FormActionButton(title: "Log out", symbol: "rectangle.portrait.and.arrow.right", isDestructive: true) {
            isConfirming = true
        } trailing: {
            if isSigningOut {
                ProgressView().controlSize(.small)
            }
        }
        .disabled(isSigningOut)
        .confirmationDialog("Log out of Waddle?", isPresented: $isConfirming, titleVisibility: .visible) {
            Button("Log out", role: .destructive, action: signOut)
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("You will stop receiving messages for this account on this device until you sign in again.")
        }
    }

    private func signOut() {
        isSigningOut = true
        Task {
            await app.signOut()
            isSigningOut = false
        }
    }
}
