import SwiftUI
import WaddleKit

/// Everything unread in your rooms, one card per room with its messages
/// and thread replies, newest first: the native counterpart of the web
/// client's Inbox.
struct InboxView: View {
    @Environment(SessionCoordinator.self) private var session
    /// How this Inbox opens a room: pushed on the phone tab's stack, or
    /// selected in the split view.
    let style: ConversationLinkStyle

    var body: some View {
        InboxScreen(style: style)
            .refreshable { await session.reloadUnreadOverview() }
            .task(id: session.connection == .online) {
                await session.loadUnreadOverviewIfNeeded()
            }
            .task(id: InboxRefreshKey(session: session)) {
                // Coalesce a burst of inbox pushes.
                try? await Task.sleep(for: .milliseconds(300))
                guard !Task.isCancelled, session.unreadOverview.hasLoaded else { return }
                await session.refreshUnreadOverview()
            }
    }
}

struct InboxScreen: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @State private var gallerySelection: MediaGallery.Image.ID?
    let style: ConversationLinkStyle

    var body: some View {
        let overview = session.unreadOverview
        ScrollView {
            LazyVStack(spacing: Theme.Spacing.l) {
                if overview.didFail, !overview.isLoading, !overview.groups.isEmpty {
                    Label("Couldn't load unread", systemImage: "exclamationmark.triangle")
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.dangerText)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                ForEach(overview.groups) { group in
                    InboxRoomCard(
                        group: group,
                        onOpenRoom: { open(group.conversation) },
                        onOpenThread: { open($0) },
                        openImage: { gallerySelection = $0 }
                    )
                }
            }
            .padding(Theme.Spacing.l)
            .frame(maxWidth: Self.readableWidth)
            .frame(maxWidth: .infinity)
        }
        .background(Theme.Colors.bg)
        .navigationTitle("Inbox")
        .overlay { placeholder(overview).allowsHitTesting(false) }
        .modifier(MediaGalleryPresentation(
            selection: $gallerySelection,
            items: overview.groups.flatMap { $0.messages + $0.threads.flatMap(\.messages) }
        ))
        .toolbar {
            if case .sidebar = style {
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await session.reloadUnreadOverview() }
                    } label: {
                        Label("Refresh", systemImage: "arrow.clockwise")
                            .labelStyle(.titleAndIcon)
                    }
                    .disabled(overview.isLoading)
                    .accessibilityLabel("Refresh unread")
                    .help("Refresh unread")
                }
            }
        }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button {
                    markAllRead()
                } label: {
                    Label("Mark all as read", systemImage: "checkmark.circle")
                }
                .disabled(overview.groups.isEmpty || overview.isLoading)
                .help("Mark all as read")
            }
        }
    }

    /// Web `sizes.read`: a comfortable line length on a wide window.
    private static var readableWidth: CGFloat { 720 }

    @ViewBuilder
    private func placeholder(_ overview: UnreadOverviewStore) -> some View {
        if overview.groups.isEmpty {
            if overview.isLoading || !overview.hasLoaded {
                VStack(spacing: Theme.Spacing.s) {
                    ProgressView()
                        .accessibilityHidden(true)
                    Text("Loading unread…")
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.fgMuted)
                }
            } else if overview.didFail {
                EmptyStateView(
                    title: "Couldn't load unread",
                    message: "Try refreshing again.",
                    symbol: "exclamationmark.triangle"
                )
            } else {
                EmptyStateView(
                    title: "You're all caught up",
                    message: "Unread messages and replies from your rooms show up here.",
                    symbol: "tray"
                )
            }
        }
    }

    private func open(_ conversation: ConversationID) {
        switch style {
        case .phone:
            navigation.inboxPath.append(.conversation(conversation))
        case .sidebar:
            navigation.open(conversation)
        }
    }

    private func open(_ thread: ThreadKey) {
        switch style {
        case .phone:
            navigation.inboxPath.append(.thread(.room(thread.room), rootID: thread.threadID))
        case .sidebar:
            navigation.open(.room(thread.room))
            navigation.openThread(thread.threadID, in: .room(thread.room), usesInspector: true)
        }
    }

    private func markAllRead() {
        let session = self.session
        Task {
            await session.markOverviewRead()
            await session.refreshUnreadOverview()
        }
    }
}
