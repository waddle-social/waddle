import SwiftUI

/// Completion changes the sample even when a scroller-started scroll did not move.
struct TimelineEdgeVisibility: Equatable, Sendable {
    let generation: Int
    let visible: Bool
}

struct TimelineWindowEdge: View {
    let generation: Int
    /// The scroll generation the button was rendered with, and whether the reader pressed it.
    let grow: (Int, Bool) -> Void

    var body: some View {
        Button("Show earlier messages") { grow(generation, true) }
            .buttonStyle(.borderless)
            .huddleText(Theme.Typography.caption.weight(600))
            .foregroundStyle(Theme.Colors.actionText)
            .frame(maxWidth: .infinity)
            .padding(.vertical, Theme.Spacing.m)
            .onGeometryChange(for: TimelineEdgeVisibility.self) { [generation] geometry in
                let visible = geometry.bounds(of: .scrollView).map {
                    $0.height > 0 && $0.minY <= 0 && $0.maxY >= geometry.size.height
                } ?? false
                return TimelineEdgeVisibility(generation: generation, visible: visible)
            } action: { sample in
                if sample.visible { grow(sample.generation, false) }
            }
    }
}
