import SwiftUI

/// Measure the actual live edge, even while a lazy stack is estimating other rows.
struct ThreadLatestEdge: ViewModifier {
    let newestFirst: Bool
    let isRestoring: Bool
    let exactVisibility: Bool
    let report: (Bool) -> Void

    init(newestFirst: Bool, isRestoring: Bool, exactVisibility: Bool = false, report: @escaping (Bool) -> Void) {
        self.newestFirst = newestFirst
        self.isRestoring = isRestoring
        self.exactVisibility = exactVisibility
        self.report = report
    }

    func body(content: Content) -> some View {
        content
            .onGeometryChange(for: Bool?.self) { geometry in
                guard !isRestoring, let viewport = geometry.bounds(of: .scrollView), viewport.height > 0 else { return nil }
                if exactVisibility {
                    return viewport.minY < geometry.size.height && viewport.maxY > 0
                }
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
