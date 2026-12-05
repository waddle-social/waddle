import SwiftUI
import WaddleKit

struct ThreadViewportRequest: Equatable {
    private let id = UUID()
    let animated: Bool

    init(animated: Bool) {
        self.animated = animated
    }
}

struct ThreadViewportRestoration: Equatable, Sendable {
    let id = UUID()
    let row: ThreadViewport.Row
    let fallback: [ThreadViewport.Row]
}

/// Layout measurements the timeline can read during a page update without
/// rebuilding on every scroll.
@MainActor
final class ThreadViewportMeasurements {
    private struct Measurement: Equatable, Sendable {
        let row: ThreadViewport.Row
        let restoration: ThreadViewportRestoration?
    }

    private var positions: [String: ThreadViewport.Row] = [:]
    var rows: [ThreadViewport.Row] { Array(positions.values) }
    var isAtLatest = true
    /// Hosted checks can inspect a row's environment without changing its layout.
    var rowProbe: ((String) -> AnyView)?

    @ViewBuilder
    func measure(
        _ row: some View, id: String, restoration: ThreadViewportRestoration?,
        restore: @escaping (ThreadViewportRestoration, ThreadViewport.Row) -> Void
    ) -> some View {
        let target = restoration?.row.id == id ? restoration : nil
        let measured = row
            .onGeometryChange(for: Measurement?.self) { geometry in
                guard let row = viewportRow(geometry, id: id) else { return nil }
                guard row.visibleFraction > 0 || target != nil else { return nil }
                return Measurement(row: row, restoration: target)
            } action: { measurement in
                let row = measurement?.row
                self.positions[id] = (row?.visibleFraction ?? 0) > 0 ? row : nil
                if let measurement, let target = measurement.restoration {
                    Task { @MainActor in restore(target, measurement.row) }
                }
            }
            .onDisappear { self.positions[id] = nil }
        if let rowProbe {
            measured.background { rowProbe(id) }
        } else {
            measured
        }
    }
}

struct ThreadScrollAnchor: ViewModifier {
    let newestFirst: Bool
    let request: ThreadViewportRequest?
    @State private var topRowID: String?

    static let liveEdgeID = "thread-live-edge"

    init(newestFirst: Bool, request: ThreadViewportRequest?) {
        self.newestFirst = newestFirst
        self.request = request
    }

    func body(content: Content) -> some View {
        if #available(iOS 18.0, macOS 15.0, *) {
            content.modifier(ThreadEdgeScroll(
                newestFirst: newestFirst, request: request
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
    @State private var position = ScrollPosition(idType: String.self)

    init(newestFirst: Bool, request: ThreadViewportRequest?) {
        self.newestFirst = newestFirst
        self.request = request
    }

    func body(content: Content) -> some View {
        let anchor: UnitPoint = newestFirst ? .top : .bottom
        content
            .defaultScrollAnchor(anchor, for: .initialOffset)
            .defaultScrollAnchor(anchor, for: .alignment)
            .scrollPosition($position, anchor: .top)
            .onChange(of: request) {
                guard let request else { return }
                withAnimation(request.animated ? .easeOut(duration: 0.25) : nil) {
                    position.scrollTo(edge: newestFirst ? .top : .bottom)
                }
            }
    }
}

/// Measure the actual live edge, even when a lazy stack is still estimating
/// the heights of other rows. The edge doubles as the timeline's padding.
struct ThreadLatestEdge: ViewModifier {
    let newestFirst: Bool
    let isRestoring: Bool
    let report: (Bool) -> Void

    func body(content: Content) -> some View {
        content
            .onGeometryChange(for: Bool?.self) { geometry in
                guard !isRestoring, let viewport = geometry.bounds(of: .scrollView), viewport.height > 0 else { return nil }
                let distance = newestFirst ? viewport.minY : geometry.size.height - viewport.maxY
                return distance <= Theme.Spacing.l
            } action: { atLatest in
                if let atLatest { report(atLatest) }
            }
            .onDisappear { report(false) }
    }
}

struct ThreadEdgeVisibility: ViewModifier {
    @Binding var isVisible: Bool

    func body(content: Content) -> some View {
        content
            .onGeometryChange(for: Bool.self) { geometry in
                (viewportRow(geometry, id: "")?.visibleFraction ?? 0) >= 0.1
            } action: { visible in
                Task { @MainActor in isVisible = visible }
            }
            .onDisappear { isVisible = false }
    }
}

private func viewportRow(_ geometry: GeometryProxy, id: String) -> ThreadViewport.Row? {
    guard let viewport = geometry.bounds(of: .scrollView) else { return nil }
    return ThreadViewport.Row(id: id, top: -viewport.minY, height: geometry.size.height, viewportHeight: viewport.height)
}
