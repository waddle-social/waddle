import SwiftUI
import WaddleKit

struct TimelineScroller: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.calendar) private var calendar
    @Environment(\.timeZone) private var timeZone

    @State private var model: TimelineWindowModel
    @State private var feedCache = TimelineFeedCache()
    @State private var openImage = TimelineOpenImage()
    @State private var topRowID: String?
    @State private var leavingLiveEdge = SettlingReport()

    let conversation: ConversationID
    let header: ConversationHeaderText
    let unreadAnchorID: String?
    let newestFirst: Bool
    let keepsNewestRowsLive: Bool

    private static let liveEdgeID = "timeline-live-edge"

    init(
        conversation: ConversationID, header: ConversationHeaderText, unreadAnchorID: String?,
        newestFirst: Bool, keepsNewestRowsLive: Bool
    ) {
        self.conversation = conversation
        self.header = header
        self.unreadAnchorID = unreadAnchorID
        self.newestFirst = newestFirst
        self.keepsNewestRowsLive = keepsNewestRowsLive
        let sizes: TimelineWindow.Sizes = keepsNewestRowsLive && !newestFirst ? TimelineListMode.liveWindow : .standard
        _model = State(initialValue: TimelineWindowModel(sizes: sizes, newestFirst: newestFirst))
    }

    var body: some View {
        @Bindable var gallery = openImage
        let timeline = session.timelines.timeline(for: conversation)
        let revision = timeline.revision
        let _ = model.synchronize(
            with: timeline, protecting: actions.keyboardFocusedMessageID,
            reveal: actions.scrollRequest, unread: unreadAnchorID, keepsNewestRowsLive: keepsNewestRowsLive
        )
        let mode = model.mode
        let range = model.renderedRange
        let feed = feedCache.feed(for: timeline, range: range, layout: layout)
        let missingReveal = actions.scrollRequest.flatMap {
            timeline.feedIndex.position(of: $0) == nil ? $0 : nil
        }
        let jump = {
            #if os(macOS)
            actions.keyboard.clear()
            #endif
            // A replaced reveal never gets to clear its request.
            actions.scrollRequest = nil
            model.jumpToLatest(in: timeline.feedIndex)
        }
        ScrollViewReader { proxy in
            ScrollView {
                if mode == .live {
                    TimelineLiveStack(chunks: model.chunks, entries: feed.entries) {
                        TimelineLiveOlderEnd(model: model, timeline: timeline, header: header, range: range, revision: revision)
                    } liveEdge: {
                        // The marker is the very end of the content, below the bottom spacing, so
                        // a scroll to it rests where the list rests by itself. With the spacing
                        // after it, every follow and trim moved the list by that much.
                        Color.clear.frame(height: Theme.Spacing.s)
                        TimelineLiveMarker(model: model, id: Self.liveEdgeID, enabled: !range.isEmpty)
                    }
                    // Live rows are mounted before the reader reaches them.
                    .environment(\.messageMediaLoading, .liveTimeline)
                    .onGeometryChange(for: TimelineLiveLayoutSample.self) { geometry in
                        TimelineLiveLayoutSample(
                            viewport: geometry.bounds(of: .scrollView)?.height ?? 0,
                            height: geometry.size.height, count: range.count
                        )
                    } action: { sample in
                        model.estimateFirstPaint(viewport: Double(sample.viewport), height: Double(sample.height), count: sample.count)
                    }
                } else {
                    lazyStack(feed: feed, timeline: timeline)
                }
            }
            .defaultScrollAnchor(newestFirst ? .top : .bottom)
            .scrollDismissesKeyboard(.interactively)
            .messageTimelineKeyboard(feed: feed, moveBeyondWindow: keyboardMove(in: timeline)) { id in
                model.focus(id, in: timeline.feedIndex)
            }
            .modifier(TopRowTracking(isActive: newestFirst, topRowID: $topRowID))
            .modifier(TimelineScrollerEffects(
                conversation: conversation, timeline: timeline, model: model, feed: feed, proxy: proxy,
                mode: mode, renderedRange: range, revision: revision, liveEdgeID: Self.liveEdgeID,
                missingReveal: missingReveal, jump: jump
            ))
        }
        .environment(\.timelineOpenImage, openImage)
        .modifier(MediaGalleryPresentation(
            selection: $gallery.selection, items: newestFirst ? timeline.feedItems.reversed() : timeline.feedItems
        ))
    }

    private func lazyStack(feed: TimelineFeed, timeline: ConversationTimeline) -> some View {
        LazyVStack(alignment: .leading, spacing: 0) {
            if newestFirst { liveEdge } else { olderEnd(timeline) }
            ForEach(feed.entries) { entry in
                MessageRow(entry: entry)
                    .modifier(TimelineRowProbing(id: entry.id, entry: entry))
                    .id(entry.id)
            }
            if newestFirst { olderEnd(timeline) } else { liveEdge }
        }
        .scrollTargetLayout()
        .onAppear {
            model.lazyStackAppeared()
            if keepsNewestRowsLive, !newestFirst, !model.isAtLiveEdge {
                leavingLiveEdge.settle { model.showLeftLiveEdge() }
            }
        }
        .padding(newestFirst ? .top : .bottom, newestFirst ? Theme.Spacing.l : Theme.Spacing.s)
    }

    private var layout: TimelineFeed.Layout {
        var calendar = calendar
        calendar.timeZone = timeZone
        return TimelineFeed.Layout(
            unreadAnchorID: unreadAnchorID, groupingWindow: Theme.groupingWindow,
            newestFirst: newestFirst, calendar: calendar
        )
    }

    private var liveEdge: some View {
        let generation = model.completedScrollGeneration
        return Color.clear
            .frame(height: 1)
            .id(Self.liveEdgeID)
            .onAppear {
                guard model.mode == .lazy else { return }
                leavingLiveEdge.cancel()
                model.lazyMarkerAppeared()
            }
            .onDisappear {
                guard model.mode == .lazy else { return }
                model.setAtLiveEdge(false)
                leavingLiveEdge.settle { model.showLeftLiveEdge() }
            }
            .onGeometryChange(for: TimelineEdgeVisibility.self) { geometry in
                let frame = CGRect(origin: .zero, size: geometry.size)
                let visible = geometry.bounds(of: .scrollView)?.intersects(frame) ?? false
                return TimelineEdgeVisibility(generation: generation, visible: visible)
            } action: { sample in
                guard model.mode == .lazy else { return }
                model.setMarkerOnScreen(sample.visible, generation: sample.generation)
            }
            .accessibilityHidden(true)
    }

    @ViewBuilder
    private func olderEnd(_ timeline: ConversationTimeline) -> some View {
        if model.window.reachesOldest {
            // The last grow shows the header for a moment before the list is put back in place.
            let state = session.history.state(of: conversation)
            let canReenterLive = keepsNewestRowsLive && !newestFirst
            TimelineHistoryHeader(
                state: state, header: header, loadsOnAppear: !canReenterLive || !state.failed, onLoadOlder: loadOlder
            )
                .modifier(TimelineLazyHistoryVisibility(model: model, state: state, enabled: canReenterLive))
                .onChange(of: state) { _, state in model.historyStateChanged(state) }
                .onDisappear { model.historyHeaderDisappeared() }
                .onChange(of: model.isScrollPending, initial: canReenterLive && state.failed) {
                    if model.takeWaitingHistoryLoad() { loadOlder() }
                }
        } else {
            let range = model.window.range
            let revision = timeline.revision
            TimelineWindowEdge(generation: model.completedScrollGeneration) { sample, explicit in
                guard model.mode == .lazy, model.window.range == range, timeline.revision == revision,
                      model.completedScrollGeneration == sample.generation else { return }
                if sample.visible {
                    model.grow(in: timeline.feedIndex, explicit: explicit)
                } else {
                    model.olderButtonLeftViewport()
                }
            }
        }
    }

    private func loadOlder() {
        let state = session.history.state(of: conversation)
        guard model.mode == .lazy, model.window.reachesOldest else {
            model.historyLoadFinished(state)
            return
        }
        guard !model.historyLoadMustWait() else { return }
        // A failed load retries through here too ("Try again").
        guard !state.isLoading, state.failed || (state.hasLoadedLatest && state.hasMoreOlder) else {
            model.historyLoadFinished(state)
            return
        }
        Task {
            await session.loadOlder(conversation)
            // An empty terminal page changes history state without publishing any rows.
            model.historyLoadFinished(session.history.state(of: conversation))
        }
    }

    private func keyboardMove(in timeline: ConversationTimeline) -> MessageFocus.WindowMove? {
        #if os(macOS)
        let revision = timeline.revision
        return {
            guard timeline.revision == revision else { return nil }
            return model.moveFocus(in: timeline)
        }
        #else
        nil
        #endif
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

/// Runs a report only if nothing cancels it for a moment.
@MainActor
final class SettlingReport {
    private var task: Task<Void, Never>?

    func cancel() {
        task?.cancel()
        task = nil
    }

    func settle(_ report: @escaping @MainActor () -> Void) {
        cancel()
        task = Task {
            try? await Task.sleep(for: .milliseconds(150))
            if !Task.isCancelled { report() }
        }
    }
}
