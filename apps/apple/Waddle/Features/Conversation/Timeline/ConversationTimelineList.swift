import SwiftUI
import WaddleKit

/// The scrolling feed. In the chat order the newest message is at the
/// bottom and older pages load at the top; in the social order the newest
/// is at the top and older pages load at the bottom. Either way, new
/// messages keep the view pinned to the live edge only when it already
/// sits there.
struct ConversationTimelineList: View {
    @Environment(MessageActionModel.self) private var actions

    let conversation: ConversationID
    let header: ConversationHeaderText
    let unreadAnchorID: String?
    let newestFirst: Bool

    var body: some View {
        // A new list per order, so its scroll state starts over.
        TimelineScroller(
            conversation: conversation,
            header: header,
            unreadAnchorID: unreadAnchorID,
            newestFirst: newestFirst
        )
        .id(newestFirst)
        #if os(macOS)
        .onDisappear { actions.keyboard.update(rows: [], newestFirst: newestFirst) }
        #endif
    }
}

private struct TimelineScroller: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.calendar) private var calendar
    @Environment(\.timeZone) private var timeZone

    let conversation: ConversationID
    let header: ConversationHeaderText
    let unreadAnchorID: String?
    let newestFirst: Bool

    @State private var feedCache = TimelineFeedCache()
    @State private var isAtLiveEdge = true
    @State private var unseenCount = 0
    @State private var gallerySelection: MediaGallery.Image.ID?
    /// The row at the top of the viewport. The social order inserts new
    /// rows above it; bound through `scrollPosition(id:)`, the scroll view
    /// keeps that row where it was, part-scrolled offset included.
    @State private var topRowID: String?

    private static let liveEdgeID = "timeline-live-edge"

    init(conversation: ConversationID, header: ConversationHeaderText, unreadAnchorID: String?, newestFirst: Bool) {
        self.conversation = conversation
        self.header = header
        self.unreadAnchorID = unreadAnchorID
        self.newestFirst = newestFirst
    }

    private var displayCalendar: Calendar {
        var calendar = calendar
        calendar.timeZone = timeZone
        return calendar
    }

    var body: some View {
        let timeline = session.timelines.timeline(for: conversation)
        let feed = feedCache.feed(for: timeline, range: 0..<timeline.feedIndex.count, layout: TimelineFeed.Layout(
            unreadAnchorID: unreadAnchorID, groupingWindow: Theme.groupingWindow,
            newestFirst: newestFirst, calendar: displayCalendar
        ))
        let items = feed.items
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if newestFirst {
                        liveEdgeSentinel
                        rows(feed)
                        historyHeader
                    } else {
                        historyHeader
                        rows(feed)
                        liveEdgeSentinel
                    }
                }
                .scrollTargetLayout()
                // Newest first, the top row's hover toolbar needs room
                // above it.
                .padding(newestFirst ? .top : .bottom, newestFirst ? Theme.Spacing.l : Theme.Spacing.s)
            }
            .defaultScrollAnchor(newestFirst ? UnitPoint.top : UnitPoint.bottom)
            .scrollDismissesKeyboard(.interactively)
            .messageTimelineKeyboard(feed: feed) { proxy.scrollTo($0) }
            .modifier(TopRowTracking(isActive: newestFirst, topRowID: $topRowID))
            .overlay(alignment: newestFirst ? .top : .bottom) {
                if !isAtLiveEdge {
                    JumpToLatestPill(unseenCount: unseenCount, edge: newestFirst ? .top : .bottom) {
                        scrollToLiveEdge(proxy, animated: true)
                    }
                    .transition(.opacity.combined(with: .move(edge: newestFirst ? .top : .bottom)))
                }
            }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: isAtLiveEdge)
            .onChange(of: items.last?.presentationID) { oldNewest, newNewest in
                followNewest(oldNewest: oldNewest, newNewest: newNewest, items: items, proxy: proxy)
            }
            .onChange(of: items.first?.presentationID) { oldOldest, _ in
                keepPlaceAfterOlderPage(oldOldest: oldOldest, items: items, proxy: proxy)
            }
            .onChange(of: unreadAnchorID, initial: true) { _, anchor in
                // The social order opens on the newest message, with the
                // unread rows right under it; only the chat order has to
                // scroll back to where they begin.
                guard !newestFirst, let anchor else { return }
                proxy.scrollTo(anchor, anchor: .top)
            }
            .onChange(of: actions.scrollRequest, initial: true) { _, target in
                guard let target else { return }
                // Cleared on the next turn, so a page added in this same
                // update sees the request and leaves the scroll to it.
                Task { @MainActor in actions.scrollRequest = nil }
                withAnimation(reduceMotion ? nil : .easeInOut) {
                    proxy.scrollTo(target, anchor: .center)
                }
                actions.highlight(target)
            }
        }
        .modifier(MediaGalleryPresentation(selection: $gallerySelection, feed: feed))
    }

    private func rows(_ feed: TimelineFeed) -> some View {
        ForEach(feed.entries) { entry in
            MessageRow(entry: entry) { gallerySelection = $0 }
                .id(entry.id)
        }
    }

    private var historyHeader: some View {
        TimelineHistoryHeader(
            state: session.history.state(of: conversation),
            header: header,
            onLoadOlder: loadOlder
        )
    }

    /// A 1pt marker at the newest end: while it is laid out, the reader
    /// is at (or within a screen of) the live edge.
    private var liveEdgeSentinel: some View {
        Color.clear
            .frame(height: 1)
            .id(Self.liveEdgeID)
            .onAppear {
                isAtLiveEdge = true
                unseenCount = 0
            }
            .onDisappear {
                isAtLiveEdge = false
            }
    }

    private func followNewest(oldNewest: String?, newNewest: String?, items: [TimelineItem], proxy: ScrollViewProxy) {
        guard let newNewest, newNewest != oldNewest else { return }
        let sentByMe = items.last?.isMine == true
        if actions.keyboardFocusedMessageID == nil, isAtLiveEdge || sentByMe {
            scrollToLiveEdge(proxy, animated: oldNewest != nil)
            return
        }
        unseenCount += TimelineUnreadAnchor.arrivals(after: oldNewest, in: items)
    }

    /// In chat order, reveal the keyboard target after a prepend. When
    /// reading without a target, put the former first row back at the top.
    /// The social order adds older rows below the reader.
    private func keepPlaceAfterOlderPage(oldOldest: String?, items: [TimelineItem], proxy: ScrollViewProxy) {
        guard !newestFirst, actions.scrollRequest == nil,
              let oldOldest, items.first?.presentationID != oldOldest, items.contains(where: { $0.presentationID == oldOldest })
        else { return }
        var transaction = Transaction()
        transaction.disablesAnimations = true
        withTransaction(transaction) {
            if let focused = actions.keyboardFocusedMessageID, items.contains(where: { $0.presentationID == focused }) {
                proxy.scrollTo(focused)
            } else {
                proxy.scrollTo(oldOldest, anchor: .top)
            }
        }
    }

    private func scrollToLiveEdge(_ proxy: ScrollViewProxy, animated: Bool) {
        unseenCount = 0
        let anchor: UnitPoint = newestFirst ? .top : .bottom
        if animated, !reduceMotion {
            withAnimation(.easeOut(duration: 0.25)) {
                proxy.scrollTo(Self.liveEdgeID, anchor: anchor)
            }
        } else {
            proxy.scrollTo(Self.liveEdgeID, anchor: anchor)
        }
    }

    private func loadOlder() {
        let state = session.history.state(of: conversation)
        // A failed load retries through here too ("Try again").
        guard !state.isLoading, state.failed || (state.hasLoadedLatest && state.hasMoreOlder) else { return }
        Task { await session.loadOlder(conversation) }
    }
}

/// Tracks the row at the top of the viewport, in the social order only;
/// the chat order keeps its place with its own prepend handling.
private struct TopRowTracking: ViewModifier {
    let isActive: Bool
    @Binding var topRowID: String?

    func body(content: Content) -> some View {
        if isActive {
            content.scrollPosition(id: $topRowID, anchor: .top)
        } else {
            content
        }
    }
}
