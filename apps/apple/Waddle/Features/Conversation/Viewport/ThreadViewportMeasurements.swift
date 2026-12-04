import SwiftUI
import WaddleKit

/// Layout measurements a timeline can read during an update without rebuilding on every scroll.
@MainActor
final class ThreadViewportMeasurements {
    private struct Measurement: Equatable, Sendable {
        let row: ThreadViewport.Row
        // A native write can be overwritten before the next layout. Observe each attempt even at the same top.
        let restoration: ThreadViewportRestoration?
    }

    let scrollOffset = ViewportScrollOffset()
    private var positions: [String: ThreadViewport.Row] = [:]
    private var correctionTask: Task<Void, Never>?
    private var visibilityCheck: (() -> Void)?
    var rows: [ThreadViewport.Row] { Array(positions.values) }
    var isAtLatest = true

    func measure(
        _ row: some View, id: String, restoration: ThreadViewportRestoration?,
        pending: Binding<ThreadViewportRestoration?>, onVisible: (() -> Void)? = nil
    ) -> some View {
        let target = restoration.flatMap { $0.row.id == id ? $0 : nil }
        return row
            .onGeometryChange(for: Measurement?.self) { geometry in
                guard let row = viewportRow(geometry, id: id) else { return nil }
                guard row.visibleFraction > 0 || target != nil else { return nil }
                return Measurement(row: row, restoration: target)
            } action: { measurement in
                let wasVisible = self.positions[id] != nil
                if let row = measurement?.row, row.visibleFraction > 0 {
                    self.positions[id] = row
                } else {
                    self.positions[id] = nil
                }
                if let measurement, let target = measurement.restoration {
                    guard pending.wrappedValue == target else { return }
                    let offset = self.scrollOffset.sample
                    // Several samples can arrive before a native write. Apply only the latest delta.
                    self.correctionTask?.cancel()
                    self.correctionTask = Task { @MainActor in
                        guard !Task.isCancelled else { return }
                        target.correct(
                            in: measurement.row, pending: pending, measuredAt: offset,
                            readOffset: { self.scrollOffset.sample }, moveBy: self.scrollOffset.move
                        )
                    }
                } else if !wasVisible, self.positions[id] != nil, let onVisible {
                    self.checkVisibility(afterUpdating: onVisible)
                }
            }
            .onDisappear { self.positions[id] = nil }
    }

    private func checkVisibility(afterUpdating action: @escaping () -> Void) {
        // Rows becoming visible together should trigger one check of the whole viewport.
        let isScheduled = visibilityCheck != nil
        visibilityCheck = action
        guard !isScheduled else { return }
        Task { @MainActor in
            let check = visibilityCheck
            visibilityCheck = nil
            check?()
        }
    }
}

func viewportRow(_ geometry: GeometryProxy, id: String) -> ThreadViewport.Row? {
    guard let viewport = geometry.bounds(of: .scrollView) else { return nil }
    return ThreadViewport.Row(id: id, top: -viewport.minY, height: geometry.size.height, viewportHeight: viewport.height)
}
