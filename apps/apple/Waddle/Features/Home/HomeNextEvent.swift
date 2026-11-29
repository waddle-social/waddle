import SwiftUI
import WaddleKit

struct HomeNextEvent: View {
    let event: HomeEvent
    let openCalendar: () -> Void

    var body: some View {
        HuddleCard {
            HomeSectionTitle(title: "Next event")
            switch event {
            case .scheduled(let title, let when):
                Text(title)
                    .huddleText(Theme.Typography.title)
                    .foregroundStyle(Theme.Colors.fg)
                caption(when)
                calendarButton
            case .failed:
                caption("Events didn't load.")
                calendarButton
            case .loading:
                caption("Loading events…")
            case .empty:
                caption("Nothing scheduled yet. Events you post show up here.")
            }
        }
    }

    private var calendarButton: some View {
        Button("See events", action: openCalendar)
            .buttonStyle(.huddle(size: .small))
            .padding(.top, Theme.Spacing.xs)
    }

    private func caption(_ value: String) -> some View {
        Text(value)
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
    }
}
