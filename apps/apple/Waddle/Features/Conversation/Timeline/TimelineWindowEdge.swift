import SwiftUI

/// Completion changes the sample even when a scroller-started scroll did not move.
struct TimelineEdgeVisibility: Equatable, Sendable {
    let generation: Int
    let visible: Bool
    // Live fill may pause while this control stays on screen; report that transition too.
    var fillHoldsEdge = false
}

struct TimelineWindowEdge: View {
    let generation: Int
    var fillHoldsEdge = false
    /// Reports visibility changes and button presses.
    let report: (TimelineEdgeVisibility, Bool) -> Void

    var body: some View {
        Button("Show earlier messages") {
            report(TimelineEdgeVisibility(generation: generation, visible: true), true)
        }
            .buttonStyle(.borderless)
            .huddleText(Theme.Typography.caption.weight(600))
            .foregroundStyle(Theme.Colors.actionText)
            .frame(maxWidth: .infinity)
            .padding(.vertical, Theme.Spacing.m)
            .onGeometryChange(for: TimelineEdgeVisibility.self) { [generation, fillHoldsEdge] geometry in
                let visible = geometry.bounds(of: .scrollView).map {
                    $0.height > 0 && $0.minY <= 0 && $0.maxY >= geometry.size.height
                } ?? false
                return TimelineEdgeVisibility(generation: generation, visible: visible, fillHoldsEdge: fillHoldsEdge)
            } action: { sample in
                report(sample, false)
            }
            .onDisappear {
                report(TimelineEdgeVisibility(generation: generation, visible: false), false)
            }
    }
}
