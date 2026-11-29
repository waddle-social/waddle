import SwiftUI
import WaddleKit

struct ThreadReplyTimeline: View {
    enum Root: Equatable {
        case missing
        case row(id: String)
        case header
    }

    @Environment(MessageActionModel.self) private var actions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var viewportRequest: ThreadViewportRequest?
    @State private var isAtLatest = true
    @State private var isAtEarlier = false
    @State private var leftLatestWithoutReplies = false
    @State private var unseenCount = 0
    @State private var visibleRows = ThreadVisibleRows()

    let entries: [TimelineFeedEntry]
    let replies: [TimelineItem]
    let root: Root
    let replyCount: Int
    let newestFirst: Bool
    let history: ThreadHistoryStore.State
    let loadOlder: () -> Void
    let openGallery: (MediaGallery.Image.ID) -> Void

    var body: some View {
        let visibleBeforeUpdate = visibleRows.first
        let trailingRoot = entries.last.flatMap { newestFirst && root == .row(id: $0.id) ? $0 : nil }
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if newestFirst {
                        legacyLiveEdge
                        replyStatus
                    } else {
                        earlierReplies
                        rootPlaceholder
                    }
                    ForEach(entries.dropLast(trailingRoot == nil ? 0 : 1)) { entry in
                        measuredRow(entry)
                            .id(entry.id)
                    }
                    if newestFirst {
                        if let trailingRoot {
                            earlierReplies
                            row(trailingRoot).id(trailingRoot.id)
                        } else {
                            rootPlaceholder
                            earlierReplies
                        }
                    } else {
                        replyStatus
                        legacyLiveEdge
                    }
                }
                .scrollTargetLayout()
                // Room above the first row for its hover toolbar.
                .padding(.top, Theme.Spacing.l)
                .padding(.bottom, Theme.Spacing.s)
            }
            .modifier(ThreadScrollAnchor(
                newestFirst: newestFirst, request: viewportRequest, isAtLatest: $isAtLatest
            ))
            .scrollDismissesKeyboard(.interactively)
            .overlay(alignment: newestFirst ? .top : .bottom) {
                if !isAtLatest, !replies.isEmpty {
                    JumpToLatestPill(unseenCount: unseenCount, edge: newestFirst ? .top : .bottom) {
                        scrollToLatest(animated: true)
                    }
                    .transition(.opacity.combined(with: .move(edge: newestFirst ? .top : .bottom)))
                }
            }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: isAtLatest)
            .onChange(of: isAtLatest) {
                if isAtLatest { unseenCount = 0 }
                if replies.isEmpty { leftLatestWithoutReplies = !isAtLatest }
            }
            .onChange(of: replies.last?.presentationID) { previous, current in
                guard current != nil, actions.scrollRequest == nil else { return }
                if isAtLatest || (previous == nil && !leftLatestWithoutReplies) {
                    scrollToLatest(animated: previous != nil)
                } else if previous == nil {
                    unseenCount += replies.count { $0.message.source == .live && $0.countsAsUnread }
                } else {
                    unseenCount += TimelineUnreadAnchor.arrivals(after: previous, in: replies)
                }
            }
            .onChange(of: replies.first?.presentationID) { previous, _ in
                // At the absolute top SwiftUI can pin the scroll offset
                // when the older control changes. Keep the visible row,
                // including a partially visible root, at the same offset.
                guard !newestFirst, isAtEarlier, actions.scrollRequest == nil,
                      let previous, replies.contains(where: { $0.presentationID == previous }),
                      let visibleBeforeUpdate, entries.contains(where: { $0.id == visibleBeforeUpdate.id })
                else { return }
                proxy.scrollTo(visibleBeforeUpdate.id, anchor: visibleBeforeUpdate.anchor)
            }
            .onChange(of: actions.scrollRequest) { _, target in
                guard let target else { return }
                actions.scrollRequest = nil
                withAnimation(reduceMotion ? nil : .easeInOut) {
                    proxy.scrollTo(target, anchor: .center)
                }
                actions.highlight(target)
            }
        }
    }

    @ViewBuilder
    private func measuredRow(_ entry: TimelineFeedEntry) -> some View {
        if newestFirst {
            row(entry)
        } else {
            visibleRows.measure(row(entry), id: entry.id)
        }
    }

    @ViewBuilder
    private func row(_ entry: TimelineFeedEntry) -> some View {
        if root == .row(id: entry.id) {
            VStack(alignment: .leading, spacing: 0) {
                if newestFirst { divider }
                MessageRow(entry: entry, showsThreadChip: false, openImage: openGallery)
                if !newestFirst { divider }
            }
        } else {
            MessageRow(entry: entry, showsThreadChip: false, openImage: openGallery)
        }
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

    private var earlierReplies: some View {
        VStack(spacing: 0) {
            switch history {
            case .loadingOlder:
                status("Loading earlier replies…")
            case .failedOlder:
                ThreadHistoryRetry("Couldn't load earlier replies. Try again", action: loadOlder)
            case .ready(hasOlder: true):
                Button("Load earlier replies", action: loadOlder)
                    .buttonStyle(.borderless)
                    .huddleText(Theme.Typography.caption.weight(600))
                    .foregroundStyle(Theme.Colors.actionText)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, Theme.Spacing.l)
            default:
                EmptyView()
            }
        }
        .modifier(ThreadEdgeVisibility(isVisible: $isAtEarlier))
        .onChange(of: isAtEarlier) {
            if isAtEarlier, history == .ready(hasOlder: true) { loadOlder() }
        }
    }

    @ViewBuilder
    private var legacyLiveEdge: some View {
        if #unavailable(iOS 18.0, macOS 15.0) {
            Color.clear
                .frame(height: 1)
                .id(ThreadScrollAnchor.liveEdgeID)
                .modifier(ThreadEdgeVisibility(isVisible: $isAtLatest))
                .accessibilityHidden(true)
        }
    }

    private func scrollToLatest(animated: Bool) {
        unseenCount = 0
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
