import SwiftUI
import WaddleKit

struct TimelineLiveLayoutSample: Equatable, Sendable {
    let viewport: CGFloat
    let height: CGFloat
    let count: Int
}

/// Scroll settlement updates the controls and test observer, not the chunk stack.
struct TimelineScrollerEffects: ViewModifier {
    @Environment(\.timelineDidRender) private var didRender

    let conversation: ConversationID
    let timeline: ConversationTimeline
    let model: TimelineWindowModel
    let feed: TimelineFeed
    let proxy: ScrollViewProxy
    let mode: TimelineListMode
    let renderedRange: Range<Int>
    let revision: UInt64
    let liveEdgeID: String
    let missingReveal: String?
    let jump: () -> Void

    private struct FillRequest: Equatable {
        let range: Range<Int>
        let revision: UInt64
        let generation: Int
        // A pause and resume can coalesce without the view ever seeing a nil request.
        let update: Int
    }

    func body(content: Content) -> some View {
        let update = model.scrollUpdate
        // A scroll that ends in lazy mode invalidates the list, not `scrollUpdate`; without
        // this the settled state never reaches the controls or the test observer.
        let _ = model.listUpdate
        // A mode switch invalidates both this modifier and its parent. Scroll only
        // against the snapshot that contains the destination.
        let current = mode == model.mode && renderedRange == model.renderedRange && revision == timeline.revision
            && !model.awaitsLazyStack
        let fill = current && model.canFillLive
            ? FillRequest(range: renderedRange, revision: revision, generation: model.completedScrollGeneration, update: update) : nil
        let renderState = current ? didRender.map { _ in
            TimelineRenderState(
                range: model.window.range, mode: mode, renderedRange: renderedRange,
                rowIDs: feed.entries.map(\.id), revision: revision,
                reachesOldest: model.window.reachesOldest, isAtLiveEdge: model.isAtLiveEdge,
                unseenCount: model.unseenCount, showsJump: model.showsJump, isScrollPending: model.isScrollPending,
                isPinnedAtLiveEdge: model.fillHoldsEdge
            )
        } : nil
        content
            .modifier(TimelineScrollEffects(
                model: model, pending: current ? model.scroll : nil, feed: feed, proxy: proxy,
                liveEdgeID: liveEdgeID, missingReveal: current ? missingReveal : nil,
                unseenCount: model.showsJump ? model.unseenCount : nil, jump: jump,
                redelivers: mode == .live
            ))
            .onChange(of: fill, initial: true) { _, request in
                guard let request else { return }
                // Give the rendered projection a turn before inserting another five rows.
                DispatchQueue.main.async {
                    // Against what is true now, not what was true when this was queued: a request
                    // that went stale in between used to be dropped, and with the list at rest
                    // nothing queued another, so the fill stopped for good.
                    model.advanceLiveFill()
                }
            }
            .modifier(UserScrollTracking(model: model))
            .onChange(of: renderState, initial: true) { _, state in
                if let state { didRender?(conversation, state, jump) }
            }
    }
}

/// Tells the model while the reader is dragging or coasting, so a layout drift is not mistaken
/// for them. Before the scroll phase API there is no signal and the follow is not held back.
private struct UserScrollTracking: ViewModifier {
    let model: TimelineWindowModel

    func body(content: Content) -> some View {
        if #available(iOS 18.0, macOS 15.0, *) {
            content.onScrollPhaseChange { _, phase in
                model.userScroll(phase == .tracking || phase == .interacting || phase == .decelerating)
            }
        } else {
            content
        }
    }
}
