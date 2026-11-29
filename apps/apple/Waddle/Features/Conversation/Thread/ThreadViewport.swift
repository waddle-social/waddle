import SwiftUI

struct ThreadViewportRequest: Equatable {
    enum Target: Equatable {
        case latest
        case reply(String)
    }

    private let id = UUID()
    let target: Target
    let animated: Bool
}

struct ThreadScrollAnchor: ViewModifier {
    let newestFirst: Bool
    let request: ThreadViewportRequest?
    @Binding var isAtLatest: Bool
    @State private var topRowID: String?

    static let liveEdgeID = "thread-live-edge"

    func body(content: Content) -> some View {
        if #available(iOS 18.0, macOS 15.0, *) {
            content.modifier(ThreadEdgeScroll(
                newestFirst: newestFirst, request: request, isAtLatest: $isAtLatest
            ))
        } else {
            content
                .defaultScrollAnchor(newestFirst ? .top : .bottom)
                .scrollPosition(id: $topRowID, anchor: .top)
                .onChange(of: request) {
                    guard let request else { return }
                    withAnimation(request.animated ? .easeOut(duration: 0.25) : nil) {
                        switch request.target {
                        case .latest: topRowID = Self.liveEdgeID
                        case .reply(let id): topRowID = id
                        }
                    }
                }
        }
    }
}

@available(iOS 18.0, macOS 15.0, *)
private struct ThreadEdgeScroll: ViewModifier {
    let newestFirst: Bool
    let request: ThreadViewportRequest?
    @Binding var isAtLatest: Bool
    @State private var position = ScrollPosition(idType: String.self)

    func body(content: Content) -> some View {
        let anchor: UnitPoint = newestFirst ? .top : .bottom
        content
            .defaultScrollAnchor(anchor, for: .initialOffset)
            .defaultScrollAnchor(anchor, for: .alignment)
            .scrollPosition($position, anchor: .top)
            .onScrollGeometryChange(for: Bool.self) { geometry in
                let distance = newestFirst
                    ? geometry.visibleRect.minY + geometry.contentInsets.top
                    : geometry.contentSize.height - geometry.visibleRect.maxY + geometry.contentInsets.bottom
                return distance <= Theme.Spacing.l
            } action: { _, atLatest in
                Task { @MainActor in isAtLatest = atLatest }
            }
            .onChange(of: request) {
                guard let request else { return }
                withAnimation(request.animated ? .easeOut(duration: 0.25) : nil) {
                    switch request.target {
                    case .latest: position.scrollTo(edge: newestFirst ? .top : .bottom)
                    case .reply(let id): position.scrollTo(id: id, anchor: .top)
                    }
                }
            }
    }
}

struct ThreadEdgeVisibility: ViewModifier {
    @Binding var isVisible: Bool

    func body(content: Content) -> some View {
        if #available(iOS 18.0, macOS 15.0, *) {
            content.onScrollVisibilityChange(threshold: 0.1) { visible in
                Task { @MainActor in isVisible = visible }
            }
        } else {
            // Use the same lazy sentinel as the conversation feed.
            content
                .onAppear { isVisible = true }
                .onDisappear { isVisible = false }
        }
    }
}
