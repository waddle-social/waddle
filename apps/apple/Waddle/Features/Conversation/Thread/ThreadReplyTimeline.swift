import SwiftUI
import WaddleKit

struct ThreadReplyTimeline: View {
    static let olderControlID = "thread-older-replies"

    enum Root: Equatable {
        case missing
        case row(id: String)
        case header
    }

    @Environment(MessageActionModel.self) private var actions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var viewportRequest: ThreadViewportRequest?
    @State private var viewport = ThreadViewport()
    @State private var paging = ThreadPaging()
    @State private var earlierControlVisible = false
    @State private var measurements: ThreadViewportMeasurements
    @State private var restoration: ThreadViewportRestoration?

    private struct PagingObservation: Equatable {
        let visible: Bool
        let history: ThreadHistoryStore.State
    }

    private struct ViewportContent: Equatable {
        let replies: ThreadViewport.ReplyIDs
        let olderControl: ThreadHistoryStore.State?
    }

    private struct RestoreTarget: Hashable {
        let rowID: String
    }

    let feed: TimelineFeed
    let replies: [TimelineItem]
    let root: Root
    let replyCount: Int
    let history: ThreadHistoryStore.State
    let loadOlder: () -> Void
    let openGallery: (MediaGallery.Image.ID) -> Void

    init(
        feed: TimelineFeed, replies: [TimelineItem], root: Root, replyCount: Int,
        history: ThreadHistoryStore.State, loadOlder: @escaping () -> Void,
        openGallery: @escaping (MediaGallery.Image.ID) -> Void, measurements: ThreadViewportMeasurements? = nil
    ) {
        self.feed = feed
        self.replies = replies
        self.root = root
        self.replyCount = replyCount
        self.history = history
        self.loadOlder = loadOlder
        self.openGallery = openGallery
        _measurements = State(initialValue: measurements ?? ThreadViewportMeasurements())
    }

    private var newestFirst: Bool { feed.newestFirst }

    var body: some View {
        let visibleBeforeUpdate = measurements.rows
        let wasAtLatest = measurements.isAtLatest
        let entries = feed.entries
        let rootEntry = (newestFirst ? entries.last : entries.first).flatMap { root == .row(id: $0.id) ? $0 : nil }
        let replyEntries = newestFirst ? entries.dropLast(rootEntry == nil ? 0 : 1) : entries.dropFirst(rootEntry == nil ? 0 : 1)
        let earlierPlacement = ThreadPaging.placement(newestFirst: newestFirst, hasRootRow: rootEntry != nil)
        let viewportContent = ViewportContent(replies: .init(replies), olderControl: olderControl)
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if newestFirst {
                        latestEdge
                        replyStatus
                    } else {
                        if earlierPlacement == .start { earlierReplies }
                        rootPlaceholder
                        if let rootEntry {
                            measuredRow(rootEntry, proxy: proxy)
                            divider
                        }
                    }
                    ForEach(replyEntries) { entry in
                        measuredRow(entry, proxy: proxy)
                    }
                    if newestFirst {
                        if let rootEntry {
                            if earlierPlacement == .beforeRoot { earlierReplies }
                            divider
                            measuredRow(rootEntry, proxy: proxy)
                        } else {
                            rootPlaceholder
                            if earlierPlacement == .end { earlierReplies }
                        }
                    } else {
                        replyStatus
                        latestEdge
                    }
                }
                .scrollTargetLayout()
                // Room above the first row for its hover toolbar.
                .padding(.top, newestFirst ? 0 : Theme.Spacing.l)
                .padding(.bottom, newestFirst ? Theme.Spacing.s : 0)
                // Measured rows render the message and separators independently.
                .modifier(MessageRowImageOpening(action: openGallery))
            }
            .modifier(ThreadScrollAnchor(
                newestFirst: newestFirst, request: viewportRequest
            ))
            .scrollDismissesKeyboard(.interactively)
            .messageTimelineKeyboard(feed: feed) {
                restoration = nil
                proxy.scrollTo($0)
            }
            .overlay(alignment: newestFirst ? .top : .bottom) {
                if viewport.showsJump(hasReplies: !replies.isEmpty) {
                    JumpToLatestPill(unseenCount: viewport.unseenCount, edge: newestFirst ? .top : .bottom) {
                        scrollToLatest(animated: true)
                    }
                    .transition(.opacity.combined(with: .move(edge: newestFirst ? .top : .bottom)))
                }
            }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: viewport.isAtLatest)
            .onChange(of: PagingObservation(visible: earlierControlVisible, history: history)) { _, observation in
                if paging.shouldRequestOlder(visible: observation.visible, history: observation.history) {
                    loadOlder()
                }
            }
            .onChange(of: viewportContent) { previous, current in
                let retainedIDs = Set(entries.map(\.id))
                let savedRows = restoration.map { [$0.row] + $0.fallback } ?? []
                let retainedRows = savedRows.filter { retainedIDs.contains($0.id) }
                if restoration != nil, retainedRows.isEmpty { restoration = nil }
                if restoration == nil { viewport.setAtLatest(wasAtLatest) }
                let update = viewport.update(
                    from: previous.replies, to: replies, visibleRows: retainedRows.isEmpty ? visibleBeforeUpdate : retainedRows,
                    retainedIDs: retainedIDs, olderControlChanged: previous.olderControl != current.olderControl,
                    explicitScroll: actions.scrollRequest != nil
                )
                switch update {
                case .none:
                    break
                case .latest(let animated):
                    guard actions.keyboardFocusedMessageID == nil else { return }
                    scrollToLatest(animated: animated)
                case .restore(let rows):
                    restore(rows, proxy: proxy)
                }
            }
            .onChange(of: actions.scrollRequest) { _, target in
                guard let target else { return }
                restoration = nil
                actions.scrollRequest = nil
                withAnimation(reduceMotion ? nil : .easeInOut) {
                    proxy.scrollTo(target, anchor: .center)
                }
                actions.highlight(target)
            }
        }
    }

    private func measuredRow(_ entry: TimelineFeedEntry, proxy: ScrollViewProxy) -> some View {
        let row = MessageRow(entry: entry, showsThreadChip: false)
        return VStack(alignment: .leading, spacing: 0) {
            // A new page can move the day separator to another row.
            row.separators
            measurements.measure(row.message, id: entry.id, restoration: restoration) { request, destination in
                guard restoration == request else { return }
                restoration = nil
                if let anchor = request.row.anchorFraction(in: destination) {
                    scrollTo(destination.id, anchor: anchor, proxy: proxy)
                } else {
                    restore(request.fallback, proxy: proxy)
                }
            }
            .id(RestoreTarget(rowID: entry.id))
        }
        .id(entry.id)
    }

    private func restore(_ rows: [ThreadViewport.Row], proxy: ScrollViewProxy) {
        guard let row = rows.first else { return }
        restoration = ThreadViewportRestoration(row: row, fallback: Array(rows.dropFirst()))
        // Keep the target in the lazy stack until its new layout is measured.
        let anchor = min(1, max(0, row.anchorFraction(in: row) ?? 0))
        scrollTo(row.id, anchor: anchor, proxy: proxy)
    }

    private func scrollTo(_ rowID: String, anchor: CGFloat, proxy: ScrollViewProxy) {
        proxy.scrollTo(RestoreTarget(rowID: rowID), anchor: UnitPoint(x: 0.5, y: anchor))
    }

    @ViewBuilder
    private var rootPlaceholder: some View {
        switch root {
        case .header:
            divider
        case .missing:
            if history != .idle, history != .loadingLatest {
                Label("The original message isn't loaded", systemImage: "text.bubble")
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .padding(Theme.Spacing.l)
            }
        case .row:
            EmptyView()
        }
    }

    @ViewBuilder
    private var divider: some View {
        if !replies.isEmpty {
            TimelineDivider(rule: Theme.Colors.borderSoft) {
                Text(MessageThreadCardText.count(replyCount))
                    .huddleText(Theme.Typography.caption.weight(700))
                    .foregroundStyle(Theme.Colors.fgMuted)
            }
            .accessibilityElement(children: .combine)
        }
    }

    @ViewBuilder
    private var replyStatus: some View {
        if replies.isEmpty {
            switch history {
            case .idle, .loadingLatest:
                status("Loading thread…")
            case .ready(hasOlder: false):
                status("No replies yet. Start the conversation.")
            default:
                EmptyView()
            }
        }
    }

    private func status(_ title: String) -> some View {
        Text(title)
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
            .frame(maxWidth: .infinity)
            .padding(Theme.Spacing.l)
    }

    private var olderControl: ThreadHistoryStore.State? {
        switch history {
        case .loadingOlder, .failedOlder, .ready(hasOlder: true): history
        default: nil
        }
    }

    private var earlierReplies: some View {
        VStack(spacing: 0) {
            switch history {
            case .loadingOlder:
                status("Loading earlier replies…")
            case .failedOlder:
                ThreadHistoryRetry("Couldn't load earlier replies. Try again", action: requestOlder)
            case .ready(hasOlder: true):
                Button("Load earlier replies", action: requestOlder)
                    .buttonStyle(.borderless)
                    .huddleText(Theme.Typography.caption.weight(600))
                    .foregroundStyle(Theme.Colors.actionText)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, Theme.Spacing.l)
            default:
                EmptyView()
            }
        }
        .modifier(ThreadEdgeVisibility(isVisible: $earlierControlVisible))
        .id(Self.olderControlID)
    }

    private func requestOlder() {
        paging.requestedManually()
        loadOlder()
    }

    private var latestEdge: some View {
        Color.clear
            .frame(height: newestFirst ? Theme.Spacing.l : Theme.Spacing.s)
            .id(ThreadScrollAnchor.liveEdgeID)
            .modifier(ThreadLatestEdge(newestFirst: newestFirst, isRestoring: restoration != nil, report: updateLatestEdge))
            .accessibilityHidden(true)
    }

    private func updateLatestEdge(_ atLatest: Bool) {
        guard restoration == nil, measurements.isAtLatest != atLatest || viewport.isAtLatest != atLatest else { return }
        // The measurement must be available to an arriving page even if
        // SwiftUI is still drawing and the UI state write has to wait.
        measurements.isAtLatest = atLatest
        Task { @MainActor in
            if restoration == nil { viewport.setAtLatest(measurements.isAtLatest) }
        }
    }

    private func scrollToLatest(animated: Bool) {
        restoration = nil
        viewport.didJump()
        viewportRequest = ThreadViewportRequest(animated: animated && !reduceMotion)
    }
}

struct ThreadHistoryRetry: View {
    let title: String
    let action: () -> Void

    init(_ title: String, action: @escaping () -> Void) {
        self.title = title
        self.action = action
    }

    var body: some View {
        Button(title, action: action)
            .buttonStyle(.borderless)
            .huddleText(Theme.Typography.caption.weight(600))
            .foregroundStyle(Theme.Colors.dangerText)
            .frame(maxWidth: .infinity)
            .padding(.vertical, Theme.Spacing.l)
    }
}
