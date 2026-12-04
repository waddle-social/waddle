import SwiftUI
import WaddleKit

struct TimelineScroller: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.calendar) private var calendar
    @Environment(\.timeZone) private var timeZone
    @Environment(\.timelineDidRender) private var didRender

    @State private var model = TimelineWindowModel()
    @State private var feedCache = TimelineFeedCache()
    @State private var measurements = ThreadViewportMeasurements()
    @State private var restoration: ThreadViewportRestoration?
    @State private var gallerySelection: MediaGallery.Image.ID?

    let conversation: ConversationID
    let header: ConversationHeaderText
    let unreadAnchorID: String?
    let newestFirst: Bool

    private static let liveEdgeID = "timeline-live-edge"

    init(conversation: ConversationID, header: ConversationHeaderText, unreadAnchorID: String?, newestFirst: Bool) {
        self.conversation = conversation
        self.header = header
        self.unreadAnchorID = unreadAnchorID
        self.newestFirst = newestFirst
    }

    var body: some View {
        let timeline = session.timelines.timeline(for: conversation)
        let revision = timeline.revision
        let _ = model.synchronize(
            with: timeline, protecting: actions.keyboardFocusedMessageID,
            visibleRows: measurements.rows, restoring: restoration?.visibleRows,
            reveal: actions.scrollRequest, unread: newestFirst ? nil : unreadAnchorID
        )
        let feed = feedCache.feed(for: timeline, range: model.window.range, layout: layout)
        let pendingScroll = model.scroll
        let pendingRestoration = restoration
        let missingReveal = actions.scrollRequest.flatMap {
            timeline.feedIndex.position(of: $0) == nil ? $0 : nil
        }
        let window = model.window
        let jumpUnseenCount = model.showsJump ? model.unseenCount : nil
        let jump = {
            restoration = nil
            model.jumpToLatest(in: timeline.feedIndex)
        }
        let renderState = didRender.map { _ in
            TimelineRenderState(
                range: model.window.range, rowIDs: feed.entries.map(\.id), revision: revision,
                isFollowingLatest: model.window.isFollowingLatest, reachesOldest: model.window.reachesOldest,
                isAtLiveEdge: model.isAtLiveEdge, unseenCount: model.unseenCount, showsJump: jumpUnseenCount != nil,
                slideAnchor: model.slideAnchor, isRestoring: isRestoring
            )
        }
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if newestFirst { newestEnd(window, timeline: timeline) } else { oldestEnd(window, timeline: timeline) }
                    ForEach(feed.entries) { entry in
                        let row = MessageRow(entry: entry) { gallerySelection = $0 }
                        VStack(alignment: .leading, spacing: 0) {
                            row.separators
                            measurements.measure(
                                row.message, id: entry.id, restoration: pendingRestoration, pending: $restoration,
                                onVisible: {
                                    guard timeline.revision == revision,
                                          model.window.range == window.range else { return }
                                    checkVisibleRows(in: timeline)
                                }
                            )
                        }
                        .id(entry.id)
                    }
                    if newestFirst { oldestEnd(window, timeline: timeline) } else { newestEnd(window, timeline: timeline) }
                }
                .scrollTargetLayout()
                .padding(newestFirst ? .top : .bottom, newestFirst ? Theme.Spacing.l : Theme.Spacing.s)
                .background(measurements.scrollOffset.probe)
            }
            .modifier(ConversationScrollAnchor(newestFirst: newestFirst))
            .scrollDismissesKeyboard(.interactively)
            .messageTimelineKeyboard(feed: feed, moveBeyondWindow: keyboardMove(in: timeline)) { id in
                withoutViewportAnimation {
                    let replacingRestore = isRestoring
                    restoration = nil
                    model.focus(id, in: timeline.feedIndex, visibleRows: measurements.rows, replacingRestore: replacingRestore)
                }
            }
            .modifier(TimelineScrollEffects(
                model: model, pending: pendingScroll, feed: feed, proxy: proxy,
                liveEdgeID: Self.liveEdgeID, restoration: $restoration, scrollOffset: measurements.scrollOffset,
                missingReveal: missingReveal,
                unseenCount: jumpUnseenCount, jump: jump,
                pinToLatest: { measurements.scrollOffset.pin(to: newestFirst ? .top : .bottom) },
                checkVisibleRows: { checkVisibleRows(in: timeline) }
            ))
            .onChange(of: actions.keyboardFocusedMessageID) { _, id in
                if id == nil, model.window.isHeld { checkVisibleRows(in: timeline) }
            }
            .onChange(of: renderState, initial: true) { _, state in
                if let state { didRender?(conversation, state, measurements, jump) }
            }
        }
        .modifier(MediaGalleryPresentation(
            selection: $gallerySelection, items: newestFirst ? timeline.feedItems.reversed() : timeline.feedItems
        ))
    }

    private var layout: TimelineFeed.Layout {
        var calendar = calendar
        calendar.timeZone = timeZone
        return TimelineFeed.Layout(
            unreadAnchorID: unreadAnchorID, groupingWindow: Theme.groupingWindow,
            newestFirst: newestFirst, calendar: calendar
        )
    }

    private var isRestoring: Bool {
        if case .restore = model.scroll?.destination { return true }
        return restoration != nil
    }

    @ViewBuilder
    private func newestEnd(_ window: TimelineWindow, timeline: ConversationTimeline) -> some View {
        if window.isFollowingLatest {
            Color.clear
                .frame(height: 1)
                .id(Self.liveEdgeID)
                .modifier(ThreadLatestEdge(newestFirst: newestFirst, isRestoring: isRestoring, exactVisibility: true) { visible in
                    Task { @MainActor in model.setLiveEdgeVisible(visible) }
                })
                .accessibilityHidden(true)
        } else if window.isHeld || !window.reachesLatest {
            windowEdge(.newer, window: window, timeline: timeline)
        }
    }

    @ViewBuilder
    private func oldestEnd(_ window: TimelineWindow, timeline: ConversationTimeline) -> some View {
        if window.reachesOldest {
            TimelineHistoryHeader(state: session.history.state(of: conversation), header: header, onLoadOlder: loadOlder)
                .accessibilityIdentifier("timeline-history-header")
        } else {
            windowEdge(.older, window: window, timeline: timeline)
        }
    }

    private func windowEdge(
        _ direction: TimelineWindow.Direction, window: TimelineWindow, timeline: ConversationTimeline
    ) -> some View {
        let revision = timeline.revision
        return TimelineWindowEdge(direction: direction) {
            guard restoration == nil, timeline.revision == revision, model.window == window else { return }
            if window.isHeld, direction == .newer {
                model.jumpToLatest(in: timeline.feedIndex)
                return
            }
            withoutViewportAnimation {
                model.slide(direction, in: timeline.feedIndex, visibleRows: measurements.rows)
            }
        } onVisibility: { visible in
            model.setWindowEdgeVisible(visible, direction: direction)
            if visible {
                Task { @MainActor in
                    guard timeline.revision == revision, model.window == window else { return }
                    checkVisibleRows(in: timeline)
                }
            }
        }
    }

    private func checkVisibleRows(in timeline: ConversationTimeline) {
        guard restoration == nil else { return }
        withoutViewportAnimation {
            model.keepVisibleRows(measurements.rows, in: timeline.feedIndex)
        }
    }

    private func loadOlder() {
        guard model.window.reachesOldest else { return }
        let state = session.history.state(of: conversation)
        guard !state.isLoading, state.failed || (state.hasLoadedLatest && state.hasMoreOlder) else { return }
        Task { await session.loadOlder(conversation) }
    }

    private func keyboardMove(in timeline: ConversationTimeline) -> MessageFocus.WindowMove? {
        #if os(macOS)
        { direction in
            withoutViewportAnimation {
                let destination = model.moveFocus(direction, in: timeline, newestFirst: newestFirst)
                if destination != nil { restoration = nil }
                return destination
            }
        }
        #else
        nil
        #endif
    }
}
