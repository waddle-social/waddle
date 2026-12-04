import SwiftUI

struct TimelineScrollEffects: ViewModifier {
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    let model: TimelineWindowModel
    let pending: TimelineWindowModel.Scroll?
    let feed: TimelineFeed
    let proxy: ScrollViewProxy
    let liveEdgeID: String
    let missingReveal: String?
    let unseenCount: Int?
    let jump: () -> Void

    func body(content: Content) -> some View {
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
                guard let pending, model.beginScrolling(pending) else { return }
                perform(pending)
            }
            .onChange(of: missingReveal, initial: true) { _, id in
                if let id { finishReveal(id) }
            }
    }

    private func perform(_ scroll: TimelineWindowModel.Scroll) {
        switch scroll.destination {
        case .latest:
            let anchor: UnitPoint = feed.newestFirst ? .top : .bottom
            scrollExplicitly(scroll, animation: .easeOut(duration: 0.25)) {
                // Build the newest row before scrolling to the lazy marker beside it.
                if let newest = feed.items.last?.presentationID {
                    proxy.scrollTo(newest, anchor: anchor)
                }
                proxy.scrollTo(liveEdgeID, anchor: anchor)
            }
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
            model.endScrolling(scroll)
        }
    }

    private static let scrollAnimationTime = Duration.milliseconds(450)
}
