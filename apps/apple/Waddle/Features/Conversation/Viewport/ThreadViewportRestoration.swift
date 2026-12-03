import SwiftUI
import WaddleKit

struct ThreadViewportRestoration: Equatable, Sendable {
    let id = UUID()
    let row: ThreadViewport.Row
    private let otherRows: [ThreadViewport.Row]
    private var corrections = 0

    init(row: ThreadViewport.Row, otherRows: [ThreadViewport.Row] = []) {
        self.row = row
        self.otherRows = otherRows
    }

    // Keep the original positions in case another publication removes the anchor mid-restore.
    var visibleRows: [ThreadViewport.Row] { [row] + otherRows }

    private var firstPassAnchor: CGFloat {
        min(1, max(0, row.anchorFraction(in: row) ?? 0))
    }

    @MainActor
    static func restore(
        _ rows: [ThreadViewport.Row], pending: Binding<Self?>, proxy: ScrollViewProxy
    ) {
        guard let row = rows.first else { return }
        let restoration = Self(row: row, otherRows: Array(rows.dropFirst()))
        withoutViewportAnimation {
            pending.wrappedValue = restoration
            // By the row's own id: after rows are added above it the row may not be
            // built, and the lazy stack can only find an unbuilt row by that id. This
            // brings it on screen so that it is measured; the second pass places it.
            proxy.scrollTo(row.id, anchor: UnitPoint(x: 0.5, y: restoration.firstPassAnchor))
        }
        // A lazy row may never report geometry, even if its ID is still in the feed.
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(1))
            if pending.wrappedValue?.id == restoration.id { pending.wrappedValue = nil }
        }
    }

    @MainActor
    func correct(in destination: ThreadViewport.Row, pending: Binding<Self?>, moveBy: (CGFloat) -> Bool) {
        guard pending.wrappedValue == self else { return }
        withoutViewportAnimation {
            let delta = destination.top - row.top
            guard abs(delta) > 0.5, corrections < 4 else {
                pending.wrappedValue = nil
                return
            }
            var next = self
            next.corrections += 1
            pending.wrappedValue = next
            if !moveBy(delta) { pending.wrappedValue = nil }
        }
    }
}

@MainActor
func withoutViewportAnimation<Result>(_ action: () -> Result) -> Result {
    var transaction = Transaction()
    transaction.disablesAnimations = true
    return withTransaction(transaction, action)
}
