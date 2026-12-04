import SwiftUI

struct TimelineScrollEffects: ViewModifier {
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    let model: TimelineWindowModel
    let pending: TimelineWindowModel.Scroll?
    let feed: TimelineFeed
    let proxy: ScrollViewProxy
    let liveEdgeID: String
    @Binding var restoration: ThreadViewportRestoration?
    let scrollOffset: ViewportScrollOffset
    let missingReveal: String?
    let unseenCount: Int?
    let jump: () -> Void
    let pinToLatest: () -> Void
    let checkVisibleRows: () -> Void

    init(
        model: TimelineWindowModel, pending: TimelineWindowModel.Scroll?, feed: TimelineFeed,
        proxy: ScrollViewProxy, liveEdgeID: String, restoration: Binding<ThreadViewportRestoration?>,
        scrollOffset: ViewportScrollOffset, missingReveal: String?, unseenCount: Int?,
        jump: @escaping () -> Void, pinToLatest: @escaping () -> Void, checkVisibleRows: @escaping () -> Void
    ) {
        self.model = model
        self.pending = pending
        self.feed = feed
        self.proxy = proxy
        self.liveEdgeID = liveEdgeID
        _restoration = restoration
        self.scrollOffset = scrollOffset
        self.missingReveal = missingReveal
        self.unseenCount = unseenCount
        self.jump = jump
        self.pinToLatest = pinToLatest
        self.checkVisibleRows = checkVisibleRows
    }

    func body(content: Content) -> some View {
        content
            .transaction { transaction in
                if case .restore = pending?.destination {
                    transaction.animation = nil
                    transaction.disablesAnimations = true
                }
            }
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
            .onChange(of: feed) {
                if let restoration, !contains(restoration.row.id) {
                    self.restoration = nil
                }
            }
            .onChange(of: pending, initial: true) { _, pending in
                guard let pending, let destination = model.take(pending) else { return }
                perform(destination, scroll: pending)
            }
            .onChange(of: restoration != nil) { _, isRestoring in
                if !isRestoring { checkVisibleRows() }
            }
            .onChange(of: missingReveal, initial: true) { _, id in
                if let id { finishReveal(id) }
            }
    }

    private func contains(_ id: String) -> Bool {
        feed.entries.contains { $0.id == id }
    }

    private func perform(_ destination: TimelineWindowModel.Scroll.Destination, scroll: TimelineWindowModel.Scroll) {
        switch destination {
        case .restore(let rows):
            ThreadViewportRestoration.restore(
                rows.filter { contains($0.id) }, pending: $restoration, proxy: proxy, scrollOffset: scrollOffset
            )
        case .latest(let animated):
            guard animated else {
                // Already at the end: the scroll view holds on to it as the new row is laid
                // out (`ConversationScrollAnchor`). Nothing to scroll.
                return
            }
            scrollExplicitly(scroll, animation: .easeOut(duration: 0.25), then: pinToLatest) {
                // The newest row first: the lazy stack finds an unbuilt row by its id, and
                // the live-edge marker beside it can only be scrolled to once it is built.
                if let newest = feed.items.last?.presentationID {
                    proxy.scrollTo(newest, anchor: feed.newestFirst ? .top : .bottom)
                }
                proxy.scrollTo(liveEdgeID, anchor: feed.newestFirst ? .top : .bottom)
            }
        case .reveal(let id):
            guard actions.scrollRequest == id else { return }
            if contains(id) {
                scrollExplicitly(scroll, animation: .easeInOut) { proxy.scrollTo(id, anchor: .center) }
            }
            finishReveal(id)
        case .unread(let id):
            scrollExplicitly(scroll, animation: nil) { proxy.scrollTo(id, anchor: .top) }
        case .keyboard(let id):
            withoutViewportAnimation {
                scrollExplicitly(scroll, animation: nil) { proxy.scrollTo(id) }
            }
        }
    }

    private func finishReveal(_ id: String) {
        guard actions.scrollRequest == id else { return }
        actions.highlight(id)
        actions.scrollRequest = TimelineWindowModel.requestAfterHandling(id, current: actions.scrollRequest)
    }

    private func scrollExplicitly(
        _ scroll: TimelineWindowModel.Scroll, animation: Animation?, then finish: @escaping () -> Void = {},
        action: () -> Void
    ) {
        restoration = nil
        scrollOffset.stopHolding()
        model.beginScrolling(scroll)
        withAnimation(reduceMotion ? nil : animation, completionCriteria: .removed, action) {
            // Intermediate geometry from the scroll can arrive before the next layout.
            Task { @MainActor in
                model.endScrolling(scroll) {
                    finish()
                    checkVisibleRows()
                }
            }
        }
    }
}
