import SwiftUI
import WaddleKit

struct TimelineScroller: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.calendar) private var calendar
    @Environment(\.timeZone) private var timeZone
    @Environment(\.timelineDidRender) private var didRender

    @State private var model: TimelineWindowModel
    @State private var feedCache = TimelineFeedCache()
    @State private var gallerySelection: MediaGallery.Image.ID?
    @State private var topRowID: String?
    @State private var leavingLiveEdge = SettlingReport()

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
        _model = State(initialValue: TimelineWindowModel(newestFirst: newestFirst))
    }

    var body: some View {
        let timeline = session.timelines.timeline(for: conversation)
        let revision = timeline.revision
        let _ = model.synchronize(
            with: timeline, protecting: actions.keyboardFocusedMessageID,
            reveal: actions.scrollRequest, unread: unreadAnchorID
        )
        let range = model.window.range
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
        let renderState = didRender.map { _ in
            TimelineRenderState(
                range: range, rowIDs: feed.entries.map(\.id), revision: revision,
                reachesOldest: model.window.reachesOldest, isAtLiveEdge: model.isAtLiveEdge,
                unseenCount: model.unseenCount, showsJump: model.showsJump, isScrollPending: model.isScrollPending
            )
        }
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if newestFirst { liveEdge } else { olderEnd(timeline) }
                    ForEach(feed.entries) { entry in
                        MessageRow(entry: entry) { gallerySelection = $0 }
                            .modifier(TimelineRowProbing(id: entry.id))
                            .id(entry.id)
                    }
                    if newestFirst { olderEnd(timeline) } else { liveEdge }
                }
                .scrollTargetLayout()
                .padding(newestFirst ? .top : .bottom, newestFirst ? Theme.Spacing.l : Theme.Spacing.s)
            }
            .defaultScrollAnchor(newestFirst ? .top : .bottom)
            .scrollDismissesKeyboard(.interactively)
            .messageTimelineKeyboard(feed: feed, moveBeyondWindow: keyboardMove(in: timeline)) { id in
                model.focus(id, in: timeline.feedIndex)
            }
            .modifier(TopRowTracking(isActive: newestFirst, topRowID: $topRowID))
            .modifier(TimelineScrollEffects(
                model: model, pending: model.scroll, feed: feed, proxy: proxy,
                liveEdgeID: Self.liveEdgeID, missingReveal: missingReveal,
                unseenCount: model.showsJump ? model.unseenCount : nil, jump: jump
            ))
            .onChange(of: renderState, initial: true) { _, state in
                if let state { didRender?(conversation, state, jump) }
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

    private var liveEdge: some View {
        let generation = model.completedScrollGeneration
        return Color.clear
            .frame(height: 1)
            .id(Self.liveEdgeID)
            .onAppear {
                leavingLiveEdge.cancel()
                model.setAtLiveEdge(true)
            }
            .onDisappear {
                model.setAtLiveEdge(false)
                leavingLiveEdge.settle { model.showLeftLiveEdge() }
            }
            .onGeometryChange(for: TimelineEdgeVisibility.self) { geometry in
                let frame = CGRect(origin: .zero, size: geometry.size)
                let visible = geometry.bounds(of: .scrollView)?.intersects(frame) ?? false
                return TimelineEdgeVisibility(generation: generation, visible: visible)
            } action: { sample in
                model.setMarkerOnScreen(sample.visible, generation: sample.generation)
            }
            .accessibilityHidden(true)
    }

    @ViewBuilder
    private func olderEnd(_ timeline: ConversationTimeline) -> some View {
        if model.window.reachesOldest {
            // The last grow shows the header for a moment before the list is put back in place.
            TimelineHistoryHeader(state: session.history.state(of: conversation), header: header, onLoadOlder: loadOlder)
                .onDisappear { model.historyHeaderDisappeared() }
                .onChange(of: model.isScrollPending) {
                    if model.takeWaitingHistoryLoad() { loadOlder() }
                }
        } else {
            let range = model.window.range
            let revision = timeline.revision
            TimelineWindowEdge(generation: model.completedScrollGeneration) { sample, explicit in
                guard model.window.range == range, timeline.revision == revision,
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
        guard model.window.reachesOldest, !model.historyLoadMustWait() else { return }
        let state = session.history.state(of: conversation)
        // A failed load retries through here too ("Try again").
        guard !state.isLoading, state.failed || (state.hasLoadedLatest && state.hasMoreOlder) else { return }
        Task { await session.loadOlder(conversation) }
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
private final class SettlingReport {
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
