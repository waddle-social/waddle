import SwiftUI
import WaddleKit

struct TimelineWindowEdge: View {
    let direction: TimelineWindow.Direction
    let slidesOnVisibility: Bool
    let slide: () -> Void

    var body: some View {
        Button(direction == .older ? "Show earlier messages" : "Show newer messages", action: slide)
            .buttonStyle(.borderless)
            .huddleText(Theme.Typography.caption.weight(600))
            .foregroundStyle(Theme.Colors.actionText)
            .frame(maxWidth: .infinity)
            .padding(.vertical, Theme.Spacing.m)
            .onGeometryChange(for: Bool.self) { geometry in
                guard slidesOnVisibility, let viewport = geometry.bounds(of: .scrollView), viewport.height > 0 else {
                    return false
                }
                return viewport.minY < geometry.size.height && viewport.maxY > 0
            } action: { visible in
                if visible { Task { @MainActor in slide() } }
            }
    }
}
