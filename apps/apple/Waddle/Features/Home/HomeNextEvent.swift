import SwiftUI
import WaddleKit

struct HomeNextEvent: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.eventsCalendar) private var calendar
    @Environment(\.locale) private var locale

    let clock: Date?
    let openCalendar: () -> Void

    var body: some View {
        TimelineView(.everyMinute) { timeline in
            let event = HomeEvent.next(in: session, at: clock ?? timeline.date, timeZone: calendar.timeZone, locale: locale)
            card(event)
        }
    }

    private func card(_ event: HomeEvent) -> some View {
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
