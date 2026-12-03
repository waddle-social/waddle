import SwiftUI
import WaddleKit

/// Layout measurements a timeline can read during an update without rebuilding on every scroll.
@MainActor
final class ThreadViewportMeasurements {
    private struct Measurement: Equatable, Sendable {
        let row: ThreadViewport.Row
        let restoration: ThreadViewportRestoration?
    }

    private var positions: [String: ThreadViewport.Row] = [:]
    var rows: [ThreadViewport.Row] { Array(positions.values) }
    var isAtLatest = true

    func measure(
        _ row: some View, id: String, restoration: Binding<ThreadViewportRestoration?>,
        proxy: ScrollViewProxy, onVisible: ((String) -> Void)? = nil, onRestoreComplete: (() -> Void)? = nil
    ) -> some View {
        let target = restoration.wrappedValue?.row.id == id ? restoration.wrappedValue : nil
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
                    Task { @MainActor in
                        if target.correct(in: measurement.row, pending: restoration, proxy: proxy) {
                            onRestoreComplete?()
                        }
                    }
                } else if !wasVisible, self.positions[id] != nil, let onVisible {
                    Task { @MainActor in
                        guard self.positions[id] != nil else { return }
                        onVisible(id)
                    }
                }
            }
            .onDisappear { self.positions[id] = nil }
            .id(RestoreTarget(rowID: id))
    }
}

func viewportRow(_ geometry: GeometryProxy, id: String) -> ThreadViewport.Row? {
    guard let viewport = geometry.bounds(of: .scrollView) else { return nil }
    return ThreadViewport.Row(id: id, top: -viewport.minY, height: geometry.size.height, viewportHeight: viewport.height)
}
