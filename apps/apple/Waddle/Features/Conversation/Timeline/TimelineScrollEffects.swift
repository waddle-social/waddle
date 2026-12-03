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
    let unseenCount: Int?
    let jump: () -> Void

    init(
        model: TimelineWindowModel, pending: TimelineWindowModel.Scroll?, feed: TimelineFeed,
        proxy: ScrollViewProxy, liveEdgeID: String, restoration: Binding<ThreadViewportRestoration?>,
        unseenCount: Int?, jump: @escaping () -> Void
    ) {
        self.model = model
        self.pending = pending
        self.feed = feed
        self.proxy = proxy
        self.liveEdgeID = liveEdgeID
        _restoration = restoration
        self.unseenCount = unseenCount
        self.jump = jump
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
                        JumpToLatestPill(unseenCount: unseenCount, edge: feed.newestFirst ? .top : .bottom) {
                            restoration = nil
                            jump()
                        }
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
    }

    private func contains(_ id: String) -> Bool {
        feed.entries.contains { $0.id == id }
    }

    private func perform(_ destination: TimelineWindowModel.Scroll.Destination, scroll: TimelineWindowModel.Scroll) {
        switch destination {
        case .restore(let rows):
            ThreadViewportRestoration.restore(rows.filter { contains($0.id) }, pending: $restoration, proxy: proxy)
        case .latest(let animated):
            restoration = nil
            scrollExplicitly(scroll, animation: animated ? .easeOut(duration: 0.25) : nil) {
                proxy.scrollTo(liveEdgeID, anchor: feed.newestFirst ? .top : .bottom)
            }
        case .reveal(let id, let loaded):
            guard actions.scrollRequest == id else { return }
            restoration = nil
            if !loaded || contains(id) {
                scrollExplicitly(scroll, animation: .easeInOut) { proxy.scrollTo(id, anchor: .center) }
                actions.highlight(id)
            }
            actions.scrollRequest = TimelineWindowModel.requestAfterHandling(id, current: actions.scrollRequest)
        case .unread(let id):
            restoration = nil
            scrollExplicitly(scroll, animation: nil) { proxy.scrollTo(id, anchor: .top) }
        case .keyboard(let id):
            withoutViewportAnimation {
                restoration = nil
                proxy.scrollTo(id)
            }
        }
    }

    private func scrollExplicitly(_ scroll: TimelineWindowModel.Scroll, animation: Animation?, action: () -> Void) {
        model.beginScrolling(scroll)
        withAnimation(reduceMotion ? nil : animation, completionCriteria: .removed, action) {
            // Intermediate geometry from the scroll can arrive before the next layout.
            Task { @MainActor in model.endScrolling(scroll) }
        }
    }
}
