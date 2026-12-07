import SwiftUI
import WaddleKit

/// First-run and signed-out screen (web `signin-many`): pick a provider,
/// then approve the device code (RFC 8628) in the browser. With other
/// accounts on this device it also offers them, and Cancel while one more
/// is being added.
struct SignInView: View {
    @Environment(AppState.self) private var app

    init() {}

    var body: some View {
        let tiles = app.accountTiles
        // A saved account that needs sign-in must still be removable,
        // including when no account has a shell yet.
        let expiredAccounts = tiles.filter { $0.status == .needsSignIn }
        let otherAccounts = tiles.filter { $0.status != .needsSignIn && (app.isAddingAccount || !$0.isSelected) }
        SignInScreen(
            server: app.server,
            stage: SignInScreen.Stage(app),
            errorMessage: app.errorMessage
        )
        // Sign-in covers the shell, or stands in for an account that has
        // none: a call on another account is still seen and answered.
        .safeAreaInset(edge: .top) { CallDock(isInSheet: true) }
        .safeAreaInset(edge: .bottom) {
            if isCancellable || !otherAccounts.isEmpty || !expiredAccounts.isEmpty {
                SignInAccountsBar(accounts: otherAccounts, expiredAccounts: expiredAccounts, isAddingAccount: isCancellable)
            }
        }
    }

    /// Sign-in over the shell can always be closed.
    private var isCancellable: Bool { app.isAddingAccount || app.isSigningInOverShell }

}

/// Under the sign-in card: back to an account already on this device.
struct SignInAccountsBar: View {
    @Environment(AppState.self) private var app
    let accounts: [AccountTile]
    let expiredAccounts: [AccountTile]
    let isAddingAccount: Bool
    @State private var confirming: AccountSignOutConfirmation?

    var body: some View {
        HStack(spacing: Theme.Spacing.s) {
            if !accounts.isEmpty || !expiredAccounts.isEmpty {
                Menu {
                    if !accounts.isEmpty {
                        Section("Use another account") {
                            ForEach(accounts) { account in
                                Button(account.identityLabel) {
                                    Task { await app.switchAccount(to: account.id) }
                                }
                                .disabled(app.signingOutAccounts.contains(account.id))
                            }
                        }
                    }
                    if !expiredAccounts.isEmpty {
                        Section("Sign out") {
                            ForEach(expiredAccounts) { tile in
                                let target = AccountSignOutConfirmation(account: tile)
                                Button("Sign out of \(tile.identityLabel)", role: .destructive) {
                                    confirming = target
                                }
                                .disabled(app.signingOutAccounts.contains(tile.id))
                            }
                        }
                    }
                } label: {
                    Label(expiredAccounts.isEmpty ? "Use another account" : "Manage accounts", systemImage: "person.2")
                }
                .menuStyle(.button)
                .buttonStyle(.huddle(size: .large))
                .fixedSize()
                .confirmAccountSignOut($confirming) { await app.signOut($0) }
            }
            if isAddingAccount {
                Button("Cancel", role: .cancel) {
                    Task { await app.cancelAddAccount() }
                }
                .buttonStyle(.huddle(size: .large))
            }
        }
        .frame(maxWidth: .infinity)
        .padding(Theme.Spacing.l)
        .background(Theme.Colors.bg)
    }
}

/// Which frame sign-in follows: the web card on iPad and Mac, Android
/// `login` on iPhone. They differ in their copy as well as their chrome.
enum SignInLayout {
    /// Web `signin-many`: a bordered card.
    case card
    /// Android `login`: the plain column.
    case column

    /// "GitHub" under a "Sign in with" heading on the web card; "Continue
    /// with GitHub" on Android. A lone provider reads "Sign in with GitHub"
    /// on the web too.
    func buttonTitle(for provider: AuthProvider, isOnly: Bool) -> String {
        switch self {
        case .card: return isOnly ? "Sign in with \(provider.title)" : provider.title
        case .column: return "Continue with \(provider.title)"
        }
    }
}

/// The sign-in screen for a given state, so it can be drawn without a
/// server. Its buttons still act through `AppState`.
struct SignInScreen: View {
    enum Stage: Equatable {
        case loadingProviders
        case providers([AuthProvider])
        case authorizing(DeviceAuthorization)

        @MainActor
        init(_ app: AppState) {
            if case let .authorizing(authorization) = app.phase {
                self = .authorizing(authorization)
            } else if app.isLoadingProviders {
                self = .loadingProviders
            } else {
                self = .providers(app.providers)
            }
        }
    }

    let server: URL
    let stage: Stage
    let errorMessage: String?
    #if os(iOS)
    @Environment(\.horizontalSizeClass) private var sizeClass
    #endif

    private var layout: SignInLayout {
        #if os(iOS)
        return sizeClass == .compact ? .column : .card
        #else
        return .card
        #endif
    }

    var body: some View {
        GeometryReader { proxy in
            ScrollView {
                VStack(spacing: Theme.Spacing.xl) {
                    SignInHeader(layout: layout)
                    SignInCard(layout: layout) {
                        content
                    }
                }
                .padding(.horizontal, Theme.Spacing.xl)
                .padding(.vertical, Theme.Spacing.xl * 2)
                .frame(maxWidth: .infinity, minHeight: proxy.size.height)
            }
            .scrollBounceBehavior(.basedOnSize)
        }
        .background(Theme.Colors.bg.ignoresSafeArea())
        #if os(macOS)
        .frame(minWidth: 480, minHeight: 560)
        #endif
    }

    @ViewBuilder
    private var content: some View {
        switch stage {
        case let .authorizing(authorization):
            SignInAuthorizingPanel(authorization: authorization, errorMessage: errorMessage)
                .transition(.opacity)
        case .loadingProviders:
            providers(nil)
        case let .providers(providers):
            self.providers(providers)
        }
    }

    /// The web card leads with the server; Android leads with the
    /// buttons and keeps the server at the foot.
    @ViewBuilder
    private func providers(_ providers: [AuthProvider]?) -> some View {
        let isReachable = providers?.isEmpty == false
        switch layout {
        case .card:
            SignInServerRow(server: server, isReachable: isReachable)
            HuddleDivider()
            SignInProviderPanel(providers: providers, errorMessage: errorMessage, layout: layout)
        case .column:
            SignInProviderPanel(providers: providers, errorMessage: errorMessage, layout: layout)
            HuddleDivider()
            SignInServerRow(server: server, isReachable: isReachable)
        }
    }
}

/// Brand mark, the title and the tagline: the web's "Sign in to Waddle",
/// or Android's wordmark and "Your community, live."
private struct SignInHeader: View {
    let layout: SignInLayout

    var body: some View {
        VStack(spacing: Theme.Spacing.s) {
            WaddleBrandMark(size: Theme.Size.signInMark)
                .padding(.bottom, Theme.Spacing.xs)
            switch layout {
            case .card:
                Text("Sign in to Waddle")
                    .huddleText(Theme.Typography.headline)
                    .foregroundStyle(Theme.Colors.fg)
                    .accessibilityAddTraits(.isHeader)
                Text("Rooms, discussions, and the people in them.")
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fgMuted)
            case .column:
                SignInWordmark()
                    .accessibilityAddTraits(.isHeader)
                Text("Your community, live. See who's around and drop into a huddle.")
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fgMuted)
            }
        }
        .multilineTextAlignment(.center)
        .accessibilityElement(children: .combine)
    }
}

/// "waddle." with the dot in the live colour (Android `login`).
private struct SignInWordmark: View {
    var body: some View {
        Text("waddle\(Text(".").foregroundStyle(Theme.Colors.live))")
            .foregroundStyle(Theme.Colors.fg)
            .huddleText(Theme.Typography.display)
            .accessibilityLabel(Text("Waddle"))
    }
}
