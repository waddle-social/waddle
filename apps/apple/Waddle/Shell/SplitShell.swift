import SwiftUI
import WaddleKit

/// iPad and Mac: sidebar, conversation, and an inspector for threads,
/// details and pins. A call in session takes a stage beside its conversation.
struct SplitShell: View {
    @Environment(AppState.self) private var app
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(CallStageModel.self) private var callStage
    @Environment(CallWindowLayout.self) private var layout: CallWindowLayout?
    @CallPlatform private var callPlatform
    @State private var columnVisibility = NavigationSplitViewVisibility.all

    var homeClock: Date?

    /// A full-screen call has the window to itself: no sidebar, toolbar or inspector.
    private var isCallFullScreen: Bool {
        callStage.surface(of: session.calls.state, open: navigation.selection, platform: callPlatform, in: layout) == .fullscreen
    }

    var body: some View {
        @Bindable var navigation = navigation
        let isCallFullScreen = isCallFullScreen
        // The account rail takes its width beside the sidebar, not out of it.
        let rail = AccountSwitcher.showsRail(accountCount: app.accounts.accounts.count) ? AccountRail.width : 0
        NavigationSplitView(columnVisibility: columnBinding(hidingSidebar: isCallFullScreen)) {
            Sidebar()
                .navigationSplitViewColumnWidth(min: 240 + rail, ideal: 280 + rail, max: 360 + rail)
        } detail: {
            NavigationStack {
                CallSplitHost { detail }
                    .background(Theme.Colors.bg)
                    .modifier(SplitConversationToolbar())
                    #if os(macOS)
                    // The title bar continues the page ground instead of the system grey.
                    .toolbarBackground(Theme.Colors.bg, for: .windowToolbar)
                    .toolbarBackground(.visible, for: .windowToolbar)
                    .toolbar(isCallFullScreen ? .hidden : .automatic, for: .windowToolbar)
                    #else
                    .toolbar(isCallFullScreen ? .hidden : .automatic, for: .navigationBar)
                    #endif
            }
        }
        .tint(Theme.Colors.action)
        .onChange(of: isCallFullScreen) { _, isFullScreen in
            // Full screen is asked for each time: a call that lost it, as by
            // opening another conversation, comes back expanded.
            guard !isFullScreen, let sid = session.calls.state.sid else { return }
            callStage.update(sid) { $0.size = $0.size.afterFullscreenExit }
        }
        .onChange(of: columnVisibility, initial: true) { _, columns in
            layout?.sidebarColumnIsShown = columns != .detailOnly
        }
        .onChange(of: callPlatform, initial: true) { _, platform in
            layout?.shellPlatform = platform
        }
        .callFullScreen(isCallFullScreen) {
            // The window left full screen by its own button: the call steps down with it.
            guard let sid = session.calls.state.sid else { return }
            callStage.update(sid) { $0.size = $0.size.afterFullscreenExit }
        }
        .inspector(isPresented: inspectorBinding) {
            inspectorContent
                .inspectorColumnWidth(min: 300, ideal: 360, max: 480)
        }
        .modifier(InspectorEscapeShortcut(inspectorIsVisible: inspectorBinding.wrappedValue))
        .sheet(isPresented: $navigation.isQuickSwitcherPresented) {
            QuickSwitcher()
                .carryingCallDock()
        }
    }

    @ViewBuilder
    private var detail: some View {
        if let conversation = navigation.selection {
            ConversationScreen(conversation: conversation)
                .id(conversation)
        } else {
            switch navigation.splitSection {
            case .home:
                HomeDashboardView(clock: homeClock)
            case .inbox:
                InboxView(style: .sidebar)
            case .feed:
                FeedView()
            case .events:
                EventsView()
            case .people:
                PeopleView()
            case .browseRooms:
                BrowseRoomsView()
            case .admin:
                AdminView()
            }
        }
    }

    @ViewBuilder
    private var inspectorContent: some View {
        @Bindable var navigation = navigation
        if let conversation = navigation.selection, let route = navigation.inspector {
            NavigationStack(path: $navigation.inspectorDetailsPath) {
                switch route {
                case .details:
                    ConversationDetailsView(conversation: conversation)
                case let .thread(rootID):
                    ThreadScreen(conversation: conversation, rootID: rootID)
                case .pins:
                    PinnedMessagesView(conversation: conversation)
                }
            }
            .environment(\.isInInspector, true)
        }
    }

    /// The person's own choice of columns comes back when the call steps down.
    private func columnBinding(hidingSidebar: Bool) -> Binding<NavigationSplitViewVisibility> {
        Binding(
            get: { hidingSidebar ? .detailOnly : columnVisibility },
            set: { if !hidingSidebar { columnVisibility = $0 } }
        )
    }

    private var inspectorBinding: Binding<Bool> {
        Binding(
            get: { navigation.inspector != nil && navigation.selection != nil && !isCallFullScreen },
            set: { if !$0 { navigation.inspector = nil } }
        )
    }
}
