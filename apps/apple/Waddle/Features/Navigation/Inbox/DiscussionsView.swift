import SwiftUI
import WaddleKit

/// The global threads query includes both room and direct conversations.
struct DiscussionsView: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @State private var list = DiscussionList()
    @State private var query = DiscussionQuery()
    @State private var markingRead: Discussion.ID?
    @State private var readFailed = false
    let style: ConversationLinkStyle

    private struct Request: Hashable {
        let query: DiscussionQuery
        let online: Bool
    }

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: Theme.Spacing.m) {
                controls
                if list.failed {
                    HStack {
                        Label("Couldn't load discussions", systemImage: "exclamationmark.triangle")
                            .foregroundStyle(Theme.Colors.dangerText)
                        Spacer()
                        Button("Retry") { refresh() }
                            .buttonStyle(.huddle(size: .small))
                    }
                }
                if !list.entries.isEmpty {
                    Text(summary)
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                    ForEach(list.entries) { entry in
                        row(entry)
                    }
                } else if !list.failed {
                    if list.loading {
                        ProgressView("Loading discussions…")
                            .frame(maxWidth: .infinity)
                    } else {
                        EmptyStateView(
                            title: query.search.isEmpty ? "No discussions" : "Nothing matches",
                            message: query.search.isEmpty ? "Try another filter or start a thread." : "Try another search.",
                            symbol: "bubble.left.and.bubble.right"
                        )
                        .frame(maxWidth: .infinity)
                    }
                }
                if list.canLoadMore {
                    Button(list.loading ? "Loading…" : "Load more") {
                        Task { await list.loadMore(in: session) }
                    }
                    .buttonStyle(.huddle(size: .small))
                    .disabled(list.loading)
                }
            }
            .padding(Theme.Spacing.l)
            .frame(maxWidth: 720)
            .frame(maxWidth: .infinity)
        }
        .task(id: Request(query: query, online: session.connection == .online)) {
            if !query.search.isEmpty {
                try? await Task.sleep(for: .milliseconds(250))
                guard !Task.isCancelled else { return }
            }
            await list.load(query, in: session)
        }
        .refreshable { await list.load(query, in: session) }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button(action: refresh) {
                    Label("Refresh discussions", systemImage: "arrow.clockwise")
                }
                .disabled(list.loading)
                .help("Refresh discussions")
            }
        }
        .alert("Couldn't mark this discussion as read", isPresented: $readFailed) {
            Button("OK", role: .cancel) {}
        }
    }

    private var summary: String {
        let count = list.total == 1 ? "1 discussion" : "\(list.total) discussions"
        return list.unreadThreads == 0 ? count : "\(count) · \(list.unreadThreads) unread"
    }

    private var controls: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            HStack {
                Image(systemName: "magnifyingglass").accessibilityHidden(true)
                TextField("Search discussions", text: $query.search)
                if !query.search.isEmpty {
                    HuddleIconButton("Clear search", symbol: "xmark.circle.fill") { query.search = "" }
                }
            }
            .huddleField()
            ViewThatFits(in: .horizontal) {
                HStack { status; Spacer(); sort }
                VStack(alignment: .leading) { status; sort }
            }
        }
    }

    private var status: some View {
        HuddleSegmentedControl(selection: $query.status, segments: [
            .init(value: .all, title: "All"),
            .init(value: .unread, title: "Unread"),
            .init(value: .following, title: "Following"),
        ])
        .accessibilityLabel(Text("Discussion status"))
    }

    private var sort: some View {
        let title: String = switch query.sort {
        case .recent: "Recently active"
        case .unread: "Most unread"
        case .replies: "Most replies"
        }
        return HuddlePicker(title: "Sort discussions", valueTitle: title, selection: $query.sort) {
            Text("Recently active").tag(DiscussionQuery.Sort.recent)
            Text("Most unread").tag(DiscussionQuery.Sort.unread)
            Text("Most replies").tag(DiscussionQuery.Sort.replies)
        }
    }

    private func row(_ entry: Discussion) -> some View {
        let conversation = session.conversation(for: entry)
        return HStack(spacing: Theme.Spacing.s) {
            Button {
                if let conversation { open(entry, in: conversation) }
            } label: {
                HStack(spacing: Theme.Spacing.m) {
                    if let author = entry.author {
                        AvatarView(name: author, size: Theme.Size.rowAvatar)
                    }
                    VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                        HStack(spacing: Theme.Spacing.xs) {
                            if let call = entry.call {
                                Image(systemName: call.hasVideo ? "video" : "phone")
                                    .accessibilityLabel(Text(call.ended ? "Call ended" : "Call"))
                            }
                            Text(entry.title)
                                .huddleText(entry.unread > 0 ? Theme.Typography.author : Theme.Typography.body)
                                .lineLimit(1)
                        }
                        Text(detail(entry, in: conversation))
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(Theme.Colors.fgMuted)
                            .lineLimit(2)
                    }
                    Spacer(minLength: 0)
                    UnreadBadge(count: entry.unread)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(conversation == nil)
            if let announcement = session.joinableAnnouncement(for: entry) {
                Button("Join") { Task { await session.joinCall(at: announcement) } }
                    .buttonStyle(.huddle(size: .small))
            }
            if entry.unread > 0 {
                HuddleIconButton("Mark \(entry.title) as read", symbol: "checkmark.circle") {
                    markRead(entry)
                }
                .foregroundStyle(Theme.Colors.fgMuted)
                .disabled(markingRead != nil || session.connection != .online)
            }
        }
        .padding(Theme.Spacing.m)
        .huddleSurface(.card, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
    }

    private func detail(_ entry: Discussion, in conversation: ConversationID?) -> String {
        let name = conversation.map { session.directory.title(for: $0) } ?? entry.partner.description
        let channel = conversation?.isRoom == true ? "#\(name)" : name
        let replies = entry.replyCount == 1 ? "1 reply" : "\(entry.replyCount) replies"
        let activity = entry.lastActivity.map { ListTimestamp.string(for: $0) }
        return [entry.author, channel, replies, activity].compactMap { $0 }.joined(separator: " · ")
    }

    private func refresh() {
        Task { await list.load(query, in: session) }
    }

    private func markRead(_ entry: Discussion) {
        markingRead = entry.id
        Task { [session] in
            defer { markingRead = nil }
            do {
                try await session.markDiscussionRead(entry)
                await list.load(query, in: session)
            } catch {
                readFailed = true
            }
        }
    }

    private func open(_ entry: Discussion, in conversation: ConversationID) {
        switch style {
        case .phone:
            navigation.inboxPath.append(.thread(conversation, rootID: entry.threadID))
        case .sidebar:
            navigation.open(conversation)
            navigation.openThread(entry.threadID, in: conversation, usesInspector: true)
        }
    }
}
