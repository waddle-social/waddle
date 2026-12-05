import SwiftUI
import WaddleKit

/// A XEP-0201 thread: the root message, its replies, and a composer that
/// replies inside the thread. Pushed on iPhone, shown in the inspector on
/// iPad and Mac. A reply's sub-thread is a thread like any other, rooted at
/// that reply, with a way back to the thread it hangs off.
struct ThreadScreen: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.sidebarAccountKey) private var accountKey
    let conversation: ConversationID
    let rootID: String
    /// A fixed clock, for snapshots; the app follows the real one.
    var clock: Date?
    /// A row whose hover toolbar shows without a pointer, for snapshots.
    var toolbarRow: String?

    init(conversation: ConversationID, rootID: String, clock: Date? = nil, toolbarRow: String? = nil) {
        self.conversation = conversation
        self.rootID = rootID
        self.clock = clock
        self.toolbarRow = toolbarRow
    }

    var body: some View {
        ThreadContent(
            conversation: conversation,
            rootID: rootID,
            composer: ComposerDraftStore.shared.model(for: ComposerDraftStore.Key(
                account: accountKey,
                conversation: conversation,
                thread: rootID
            )),
            clock: clock,
            toolbarRow: toolbarRow
        )
        .id(rootID)
        .id(conversation)
        // The page ground: pushed on an iPhone stack or shown in the
        // inspector, nothing else paints one behind the timeline.
        .background(Theme.Colors.bg)
    }
}

private struct ThreadContent: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(AppState.self) private var app
    @Environment(NavigationModel.self) private var navigation
    /// In the iPad or Mac inspector rather than pushed on a stack.
    @Environment(\.isInInspector) private var isInInspector
    @State private var actions: MessageActionModel
    @State private var gallerySelection: MediaGallery.Image.ID?
    @State private var screenID = ConversationScreenID()

    let conversation: ConversationID
    let rootID: String
    let composer: ComposerModel
    let clock: Date?

    init(conversation: ConversationID, rootID: String, composer: ComposerModel, clock: Date?, toolbarRow: String?) {
        self.conversation = conversation
        self.rootID = rootID
        self.composer = composer
        self.clock = clock
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: rootID)
        if let toolbarRow {
            actions.holdToolbar(of: toolbarRow)
        }
        _actions = State(initialValue: actions)
    }

    var body: some View {
        let timeline = session.timelines.timeline(for: conversation)
        // An archive replacement can reveal a reply while the room rows stay the same.
        let _ = timeline.archivedRepliesRevision
        // A room thread also shows replies fetched with the MAM thread
        // filter, so a thread opened from Activity is complete even when
        // the room's loaded page does not reach back to it.
        let fetched = fetchedThread(rootID)
        let historyState = roomThread.map { session.threadHistory.state(for: $0) } ?? .ready(hasOlder: false)
        // A sub-thread just started on a reply that only its parent's fetched
        // page holds has no page of its own yet; that reply is its root.
        let root = session.threadRoot(of: rootID, in: conversation)
        let callAnchor = root.flatMap { item -> TimelineItem? in
            item.message.thread == rootID && item.callAnchor != nil && item.tombstone == nil ? item : nil
        }
        let rowRoot = callAnchor == nil ? root : nil
        let liveReplies = timeline.threadReplies(threadID: rootID)
        let replies = fetched?.merging(live: liveReplies) ?? liveReplies
        // Under the root, as on the feed's card and on web: every message
        // in the thread, its sub-threads' included.
        // Merged with the fetched replies only: `replies` already holds the
        // live ones, and a 1:1 merge does not match copies.
        // A call's announcement heads a thread whose id is not its own, so
        // its replies are not found under it: the rows shown are the count.
        let replyCount = root.flatMap { root -> Int? in
            guard root.callAnchor == nil else { return nil }
            let descendants = timeline.threadDescendants(of: root)
            return (fetched?.merging(live: descendants) ?? descendants).count
        }
            ?? replies.count
        let header = ThreadHeader(
            root: root,
            replies: replies,
            replyCount: replyCount,
            breadcrumb: session.threadBreadcrumb(of: rootID, in: conversation)
        )
        // The social order shows the newest reply first and the root,
        // the oldest message, last.
        let newestFirst = app.preferences.messageOrder.isNewestFirst
        let feed = TimelineFeed(
            items: (rowRoot.map { [$0] } ?? []) + replies,
            layout: .init(unreadAnchorID: nil, groupingWindow: Theme.groupingWindow, newestFirst: newestFirst, calendar: .current),
            thread: { subThread(of: $0, in: timeline) },
            replyParent: { timeline.item(withID: $0) }
        )
        ThreadReplyTimeline(
            feed: feed,
            replies: replies,
            root: rowRoot.map { .row(id: $0.presentationID) } ?? (callAnchor == nil ? .missing : .header),
            replyCount: replyCount,
            history: historyState,
            loadOlder: loadOlder,
            openGallery: { gallerySelection = $0 }
        )
        .id(newestFirst)
        .modifier(MediaGalleryPresentation(selection: $gallerySelection, feed: feed))
        .safeAreaInset(edge: .top, spacing: 0) {
            VStack(spacing: 0) {
                ThreadHeaderView(
                    header: header,
                    callAnchor: callAnchor,
                    clock: clock,
                    // On a phone stack whose Back already goes to the
                    // parent, the header needs no second way there.
                    showsBack: isInInspector || navigation.threadBelow(rootID, in: conversation) != header.parent?.threadID,
                    open: { thread in
                        navigation.openEnclosingThread(
                            thread,
                            along: header.breadcrumb.map(\.threadID),
                            in: conversation,
                            usesInspector: isInInspector
                        )
                    },
                    close: isInInspector ? { navigation.inspector = nil } : nil
                )
                if historyState == .failedLatest {
                    ThreadHistoryRetry("Couldn't load thread. Try again", action: retryLatest)
                }
                if historyState == .unavailable {
                    ThreadHistoryRetry("Room unavailable. Try again", action: retryLatest)
                }
                if app.preferences.messageOrder.isNewestFirst {
                    replyComposer(isSubThread: header.isSubThread)
                }
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if !app.preferences.messageOrder.isNewestFirst {
                replyComposer(isSubThread: header.isSubThread)
            }
        }
        .modifier(ConversationDropTarget(composer: composer))
        .modifier(ThreadNavigationChrome(isInspector: isInInspector, isSubThread: header.isSubThread))
        .environment(actions)
        .modifier(MessageActionDialogs(actions: actions))
        .onAppear {
            session.retainTimeline(of: conversation, for: screenID)
        }
        .task(id: roomThread) {
            guard let roomThread else { return }
            await session.openThread(roomThread, screen: screenID)
        }
        .onDisappear {
            if let roomThread {
                session.closeThread(roomThread, screen: screenID)
            }
            session.releaseTimeline(of: conversation, for: screenID)
        }
    }

    /// The session adds a sub-thread's XEP-0201 `parent` to each send.
    private func replyComposer(isSubThread: Bool) -> some View {
        ConversationComposer(
            model: composer,
            conversation: conversation,
            thread: rootID,
            placeholder: isSubThread ? "Reply in sub-thread" : "Reply in thread"
        )
    }

    /// A reply's sub-thread: the timeline's messages under it, plus any
    /// fetched when that sub-thread was last open. Nil for the root.
    private func subThread(of item: TimelineItem, in timeline: ConversationTimeline) -> ThreadSummary? {
        guard let id = item.threadTarget(inside: rootID) else { return nil }
        let descendants = timeline.threadDescendants(of: item)
        return ThreadSummary.of(replies: fetchedThread(id)?.merging(live: descendants) ?? descendants)
    }

    /// Room threads have their own inbox row and a MAM thread filter;
    /// direct-message threads have neither.
    private var roomThread: ThreadKey? {
        roomThread(rootID)
    }

    private func roomThread(_ id: String) -> ThreadKey? {
        conversation.isRoom ? ThreadKey(room: conversation.jid, threadID: id) : nil
    }

    /// What the MAM thread filter fetched for the room thread `id`.
    private func fetchedThread(_ id: String) -> ThreadHistory? {
        roomThread(id).flatMap { session.threadHistory.history(for: $0) }
    }

    private func retryLatest() {
        guard let roomThread else { return }
        Task { await session.retryThreadHistory(roomThread) }
    }

    private func loadOlder() {
        guard let roomThread else { return }
        Task { await session.loadOlderThreadHistory(roomThread) }
    }
}

/// The header is the screen's title in the inspector, where the bar is
/// hidden and the header's own button closes it. Pushed on a phone, the
/// navigation bar keeps its back button with a short title.
private struct ThreadNavigationChrome: ViewModifier {
    let isInspector: Bool
    let isSubThread: Bool

    func body(content: Content) -> some View {
        #if os(iOS)
        if isInspector {
            content.toolbar(.hidden, for: .navigationBar)
        } else {
            content
                .navigationTitle(isSubThread ? "Sub-thread" : "Thread")
                .navigationBarTitleDisplayMode(.inline)
        }
        #else
        content
        #endif
    }
}
