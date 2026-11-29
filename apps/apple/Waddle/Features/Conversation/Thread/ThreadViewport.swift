import SwiftUI

struct ThreadViewportRequest: Equatable {
    private let id = UUID()
    let animated: Bool
}

/// Non-observable layout measurements for the visible rows. The timeline
/// can read these during a page update without rebuilding on every scroll.
@MainActor
final class ThreadVisibleRows {
    private struct Position: Equatable, Sendable {
        let offset: CGFloat
        let heightDifference: CGFloat

        init?(_ geometry: GeometryProxy) {
            guard let viewport = geometry.bounds(of: .scrollView),
                  viewport.minY < geometry.size.height, viewport.maxY > 0 else { return nil }
            offset = -viewport.minY
            heightDifference = viewport.height - geometry.size.height
        }

        var anchor: UnitPoint? {
            // scrollTo aligns the same fraction of the row and viewport.
            // This fraction leaves the row at its measured top offset.
            guard heightDifference != 0 || offset == 0 else { return nil }
            return UnitPoint(x: 0.5, y: offset == 0 ? 0 : offset / heightDifference)
        }
    }

    private var positions: [String: Position] = [:]

    var first: (id: String, anchor: UnitPoint)? {
        guard let first = positions.min(by: { $0.value.offset < $1.value.offset }),
              let anchor = first.value.anchor else { return nil }
        return (first.key, anchor)
    }

    func measure(_ row: some View, id: String) -> some View {
        row.onGeometryChange(for: Position?.self) { Position($0) } action: { self.positions[id] = $0 }
            .onDisappear { self.positions[id] = nil }
    }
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
                        topRowID = Self.liveEdgeID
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
                    position.scrollTo(edge: newestFirst ? .top : .bottom)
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
