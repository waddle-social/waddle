import SwiftUI

struct TimelineScrollEffects: ViewModifier {
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.timelineScrollDidRender) private var scrollDidRender

    let model: TimelineWindowModel
    let pending: TimelineWindowModel.Scroll?
    let feed: TimelineFeed
    let proxy: ScrollViewProxy
    let liveEdgeID: String
    let missingReveal: String?
    let unseenCount: Int?
    let jump: () -> Void
    /// Live mode: also start a queued scroll a turn after the body that saw it. SwiftUI was
    /// seen to skip `onChange` for a new request now and then; in live mode the fill, the trim
    /// and every later scroll wait behind the one that was never started.
    var redelivers = false

    func body(content: Content) -> some View {
        let _ = redeliver()
        content
            .overlay(alignment: feed.newestFirst ? .top : .bottom) {
                ZStack {
                    if let unseenCount {
                        JumpToLatestPill(
                            unseenCount: unseenCount, edge: feed.newestFirst ? .top : .bottom, action: jump
                        )
                        .accessibilityIdentifier("timeline-jump-to-latest")
                        .transition(.opacity.combined(with: .move(edge: feed.newestFirst ? .top : .bottom)))
                    }
                }
                .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: unseenCount != nil)
            }
            .onChange(of: pending, initial: true) { _, pending in
                if let pending { start(pending) }
            }
            .onChange(of: missingReveal, initial: true) { _, id in
                if let id { finishReveal(id) }
            }
    }

    private func redeliver() {
        guard redelivers, let pending else { return }
        DispatchQueue.main.async {
            // Not across a hand-over to the lazy list: its rows are not laid out yet, and that
            // list starts its own scrolls.
            guard model.mode == .live, !model.awaitsLazyStack else { return }
            start(pending)
        }
    }

    /// Starts a queued scroll once: a second delivery finds it no longer queued.
    private func start(_ pending: TimelineWindowModel.Scroll) {
        guard model.scroll == pending else { return }
        scrollDidRender?(pending.destination)
        guard model.beginScrolling(pending, focused: actions.keyboardFocusedMessageID) else {
            // A canceled reveal still consumes its request, as a missing row did before.
            if case .reveal(let id) = pending.destination { finishReveal(id) }
            return
        }
        perform(pending)
    }

    private func perform(_ scroll: TimelineWindowModel.Scroll) {
        switch scroll.destination {
        case .latest:
            scrollToLiveEdge(scroll, animated: true)
        case .follow(let animated):
            scrollToLiveEdge(scroll, animated: animated)
        case .keepPlace(let id, let atTop):
            scrollExplicitly(scroll) { proxy.scrollTo(id, anchor: atTop ? .top : nil) }
        case .reveal(let id):
            let shouldReveal = actions.scrollRequest == id && feed.entries.contains { $0.id == id }
            scrollExplicitly(scroll, animation: shouldReveal ? .easeInOut : nil) {
                if shouldReveal { proxy.scrollTo(id, anchor: .center) }
            }
            finishReveal(id)
        case .unread(let id):
            scrollExplicitly(scroll) { proxy.scrollTo(id, anchor: .top) }
        case .keyboard(let id):
            scrollExplicitly(scroll) { proxy.scrollTo(id) }
        }
    }

    private func scrollToLiveEdge(_ scroll: TimelineWindowModel.Scroll, animated: Bool) {
        let anchor: UnitPoint = feed.newestFirst ? .top : .bottom
        scrollExplicitly(scroll, animation: animated ? .easeOut(duration: 0.25) : nil) {
            // Build the newest row before scrolling to the lazy marker beside it.
            if let newest = feed.items.last?.presentationID {
                proxy.scrollTo(newest, anchor: anchor)
            }
            proxy.scrollTo(liveEdgeID, anchor: anchor)
        }
    }

    private func finishReveal(_ id: String) {
        guard actions.scrollRequest == id else { return }
        actions.highlight(id)
        actions.scrollRequest = nil
    }

    private func scrollExplicitly(
        _ scroll: TimelineWindowModel.Scroll, animation: Animation? = nil, action: () -> Void
    ) {
        let animation = reduceMotion ? nil : animation
        withAnimation(animation, action)
        Task { @MainActor in
            // SwiftUI reports the animation as complete long before the scroll view stops
            // moving, so wait out the longest scroll animation used here.
            if animation != nil { try? await Task.sleep(for: Self.scrollAnimationTime) }
            model.endScrolling(scroll, focused: actions.keyboardFocusedMessageID)
        }
    }

    private static let scrollAnimationTime = Duration.milliseconds(450)
}

extension EnvironmentValues {
    /// Lets hosted checks see which scroll the scroller queued in a rendered update.
    var timelineScrollDidRender: TimelineScrollObserver? {
        get { self[TimelineScrollObserverKey.self] }
        set { self[TimelineScrollObserverKey.self] = newValue }
    }
}

typealias TimelineScrollObserver = @MainActor (TimelineWindowModel.Scroll.Destination) -> Void

private enum TimelineScrollObserverKey: EnvironmentKey {
    static let defaultValue: TimelineScrollObserver? = nil
}
