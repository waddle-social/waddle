import SwiftUI
import WaddleKit

/// Signed-out vs signed-in routing and scene lifecycle.
struct RootView: View {
    @Environment(AppState.self) private var app
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        Group {
            if let session = app.session {
                // The shown account's shell stays up while one more account
                // signs in: sign-in is a sheet over it, as on the web.
                SignedInRoot(session: session)
                    .id(ObjectIdentifier(session))
                    .sheet(isPresented: isSigningInOverShell) {
                        SignInView()
                            .environment(app)
                            .preferredColorScheme(app.preferences.appearance.colorScheme)
                            #if os(macOS)
                            .frame(minWidth: 520, minHeight: 600)
                            #endif
                    }
            } else {
                switch app.phase {
                case .launching, .signedIn:
                    LaunchView()
                case .signedOut, .authorizing:
                    SignInView()
                }
            }
        }
        #if os(macOS)
        .background(CallSurfaceWindow())
        #endif
        .preferredColorScheme(app.preferences.appearance.colorScheme)
        .animation(.default, value: app.phase)
        .task { await app.bootstrap() }
        .onChange(of: scenePhase) { _, phase in
            app.sceneActivityChanged(isActive: phase == .active)
        }
        .onChange(of: app.preferences.showsNotificationPreviews, initial: true) { _, shows in
            app.notifications.showsPreviews = shows
        }
    }
}

private extension RootView {
    /// Closing the sheet cancels the sign-in; the shell was never left.
    var isSigningInOverShell: Binding<Bool> {
        Binding {
            switch app.phase {
            case .signedOut, .authorizing: true
            case .launching, .signedIn: false
            }
        } set: { isPresented in
            if !isPresented { Task { await app.cancelAddAccount() } }
        }
    }
}

private struct LaunchView: View {
    var body: some View {
        VStack(spacing: Theme.Spacing.l) {
            WaddleBrandMark(size: 72)
            ProgressView()
                .accessibilityLabel(Text("Starting Waddle"))
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// The signed-in shell: phone tabs in compact width, a split view
/// everywhere else.
private struct SignedInRoot: View {
    @Environment(AppState.self) private var app
    let session: ActiveSession
    /// This window's own: another window has its own sidebar and pane.
    @State private var callLayout = CallWindowLayout()
    #if os(iOS)
    @Environment(\.horizontalSizeClass) private var sizeClass
    #endif

    var body: some View {
        @Bindable var navigation = session.navigation
        // Above the shell, never over it. A safe-area inset on the shell
        // does not reach the navigation bars and columns inside it, so the
        // dock takes its own room and the shell starts below it.
        VStack(spacing: 0) {
            CallDock()
            shell
        }
        .background(Theme.Colors.bg)
        #if os(macOS)
        .modifier(MacMediaGalleryHost())
        #endif
        .callCover(session: session.coordinator, stage: session.callStage, navigation: session.navigation, media: session.callMedia)
        .environment(session.coordinator)
        .environment(session.navigation)
        .environment(session.callStage)
        .environment(callLayout)
        .environment(\.sidebarAccountKey, session.account.key)
        .environment(\.callMediaControls, session.callMedia)
        .environment(\.gifProxyOrigin, session.gifProxyOrigin)
        .advertisingSelfMute(
            calls: session.coordinator.calls, media: session.callMedia,
            isOnline: session.coordinator.connection == .online
        )
        .sheet(item: $navigation.sheet) { route in
            SheetHost(route: route)
                .environment(app)
                .environment(session.coordinator)
                .environment(session.navigation)
                .environment(\.sidebarAccountKey, session.account.key)
                .environment(\.callMediaControls, session.callMedia)
                .environment(\.gifProxyOrigin, session.gifProxyOrigin)
        }
        .onChange(of: session.coordinator.directory.leftRooms.map(\.roomJID), initial: true) { _, left in
            // Also a room left on another device while it is open here.
            session.navigation.closeRooms(left)
        }
        .onChange(of: session.coordinator.destroyedRooms, initial: true) { _, deleted in
            // Also a room deleted on another device while it is open here.
            session.navigation.closeRooms(deleted)
        }
        // Privacy settings are the device's, for every account on it.
        .onChange(of: app.preferences.sendsReadReceipts) { _, sends in
            for active in app.runtimes.sessions.values { active.coordinator.sendsReadReceipts = sends }
        }
        .onChange(of: app.preferences.sendsChatStates) { _, sends in
            for active in app.runtimes.sessions.values { active.coordinator.sendsChatStates = sends }
        }
        .onChange(of: session.coordinator.connection == .online, initial: true) { _, isOnline in
            if isOnline, app.preferences.notificationsEnabled {
                AppDelegate.registerForRemoteNotifications()
            }
        }
    }

    @ViewBuilder
    private var shell: some View {
        #if os(iOS)
        if sizeClass == .compact {
            PhoneShell()
        } else {
            SplitShell()
        }
        #else
        SplitShell()
        #endif
    }
}

/// Content of every sheet route.
private struct SheetHost: View {
    @Environment(SessionCoordinator.self) private var session
    let route: SheetRoute

    var body: some View {
        content.carryingCallDock()
    }

    @ViewBuilder
    private var content: some View {
        switch route {
        case .newMessage:
            NewMessageSheet()
        case .newChannel:
            NewChannelSheet()
        case let .newChannelInSpace(space):
            NewChannelSheet(space: space)
        case .leftRooms:
            LeftRoomsSheet()
        case .browseServer:
            RemoteServerSheet(session: session)
        case .profile:
            NavigationStack { ProfileView() }
        case .settings:
            NavigationStack { SettingsView() }
        case let .search(conversation):
            SearchSheet(conversation: conversation)
        case let .peer(profile):
            PeerProfileSheet(profile: profile)
        }
    }
}
