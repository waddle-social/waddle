import SwiftUI
import WaddleKit

struct RestoreTarget: Hashable {
    let rowID: String
}

struct ThreadViewportRestoration: Equatable, Sendable {
    let id = UUID()
    let row: ThreadViewport.Row
    let fallback: [ThreadViewport.Row]

    private var firstPassAnchor: CGFloat {
        min(1, max(0, row.anchorFraction(in: row) ?? 0))
    }

    @MainActor
    static func restore(
        _ rows: [ThreadViewport.Row], pending: Binding<Self?>, proxy: ScrollViewProxy
    ) {
        guard let row = rows.first else { return }
        let restoration = Self(row: row, fallback: Array(rows.dropFirst()))
        withoutViewportAnimation {
            pending.wrappedValue = restoration
            // By the row's own id: after rows are added above it the row may not be
            // built, and the lazy stack can only find an unbuilt row by that id. This
            // brings it on screen so that it is measured; the second pass places it.
            proxy.scrollTo(row.id, anchor: UnitPoint(x: 0.5, y: restoration.firstPassAnchor))
        }
    }

    @MainActor
    func correct(in destination: ThreadViewport.Row, pending: Binding<Self?>, proxy: ScrollViewProxy) -> Bool {
        guard pending.wrappedValue == self else { return false }
        withoutViewportAnimation {
            pending.wrappedValue = nil
            if let anchor = row.anchorFraction(in: destination) {
                // A signed offset can require an anchor outside the row's bounds.
                Self.scrollTo(destination.id, anchor: anchor, proxy: proxy)
            } else {
                Self.restore(fallback, pending: pending, proxy: proxy)
            }
        }
        return pending.wrappedValue == nil
    }

    @MainActor
    private static func scrollTo(_ rowID: String, anchor: CGFloat, proxy: ScrollViewProxy) {
        proxy.scrollTo(RestoreTarget(rowID: rowID), anchor: UnitPoint(x: 0.5, y: anchor))
    }
}

@MainActor
func withoutViewportAnimation<Result>(_ action: () -> Result) -> Result {
    var transaction = Transaction()
    transaction.disablesAnimations = true
    return withTransaction(transaction, action)
}
