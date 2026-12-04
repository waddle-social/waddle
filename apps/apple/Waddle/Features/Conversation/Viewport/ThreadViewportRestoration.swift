import SwiftUI
import WaddleKit

struct ThreadViewportRestoration: Equatable, Sendable {
    let id = UUID()
    let row: ThreadViewport.Row
    private let otherRows: [ThreadViewport.Row]
    private var startingSample: ViewportScrollOffset.Sample?
    private var expectedOffset: CGFloat?
    private var rollbackOffset: CGFloat?
    private var corrections = 0

    init(row: ThreadViewport.Row, otherRows: [ThreadViewport.Row] = [], startingAt sample: ViewportScrollOffset.Sample? = nil) {
        self.row = row
        self.otherRows = otherRows
        startingSample = sample
        expectedOffset = sample?.offset
    }

    // Keep the original positions in case another publication removes the anchor mid-restore.
    var visibleRows: [ThreadViewport.Row] { [row] + otherRows }

    private var firstPassAnchor: CGFloat {
        min(1, max(0, row.anchorFraction(in: row) ?? 0))
    }

    static func anchor(in rows: [ThreadViewport.Row]) -> ThreadViewport.Row? {
        // An anchor fraction cannot position a row exactly as tall as the viewport.
        rows.first { $0.height != $0.viewportHeight } ?? rows.first
    }

    @MainActor
    static func restore(
        _ rows: [ThreadViewport.Row], pending: Binding<Self?>, proxy: ScrollViewProxy,
        scrollOffset: ViewportScrollOffset? = nil
    ) {
        guard let row = anchor(in: rows) else { return }
        scrollOffset?.stopHolding()
        var restoration = Self(row: row, otherRows: rows.filter { $0.id != row.id }, startingAt: scrollOffset?.sample)
        withoutViewportAnimation {
            pending.wrappedValue = restoration
            // By the row's own id: after rows are added above it the row may not be
            // built, and the lazy stack can only find an unbuilt row by that id. This
            // brings it on screen so that it is measured; the second pass places it.
            proxy.scrollTo(row.id, anchor: UnitPoint(x: 0.5, y: restoration.firstPassAnchor))
            if let sample = scrollOffset?.sample, sample.offset != restoration.expectedOffset {
                restoration.expectedOffset = sample.offset
                pending.wrappedValue = restoration
            }
        }
        // A lazy row may never report geometry, even if its ID is still in the feed.
        let id = restoration.id
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(1))
            if pending.wrappedValue?.id == id { pending.wrappedValue = nil }
        }
    }

    @MainActor
    func correct(
        in destination: ThreadViewport.Row, pending: Binding<Self?>,
        measuredAt sample: ViewportScrollOffset.Sample? = nil,
        readOffset: () -> ViewportScrollOffset.Sample? = { nil }, moveBy: (CGFloat) -> Bool
    ) {
        guard pending.wrappedValue == self else { return }
        withoutViewportAnimation {
            let delta = destination.top - row.top
            guard abs(delta) > 0.5, corrections < 4, accepts(sample, now: readOffset()) else {
                pending.wrappedValue = nil
                return
            }
            guard moveBy(delta) else {
                pending.wrappedValue = nil
                return
            }
            var next = self
            next.corrections += 1
            if next.startingSample == nil { next.startingSample = sample }
            next.rollbackOffset = sample?.offset
            next.expectedOffset = readOffset()?.offset
            pending.wrappedValue = next
        }
    }

    /// Whether the measurement can still be acted on. The reader's own scrolling ends the
    /// restoration: correcting against where the row was before would undo their scroll.
    /// An offset that moved for any other reason is layout (the lazy rows above being
    /// measured, SwiftUI finishing the scroll to the row), which is what this corrects.
    private func accepts(_ sample: ViewportScrollOffset.Sample?, now: ViewportScrollOffset.Sample?) -> Bool {
        guard let sample else { return true }
        if let startingSample, sample.userScrolls != startingSample.userScrolls { return false }
        if let now, now.userScrolls != sample.userScrolls { return false }
        // With a finger on the content the offset is the finger's. Only a measurement taken
        // at the offset this code last left, or at the one SwiftUI put back, is still true.
        guard sample.isInteracting || startingSample?.isInteracting == true || now?.isInteracting == true else {
            return true
        }
        guard let expectedOffset, sample == now else { return false }
        return abs(sample.offset - expectedOffset) < 0.5
            || rollbackOffset.map { abs(sample.offset - $0) < 0.5 } == true
    }
}

@MainActor
func withoutViewportAnimation<Result>(_ action: () -> Result) -> Result {
    var transaction = Transaction()
    transaction.disablesAnimations = true
    return withTransaction(transaction, action)
}
