import SwiftUI
import WaddleKit

struct HomeHero: View {
    @Environment(\.eventsCalendar) private var calendar
    @Environment(\.locale) private var locale

    let home: HomeDashboard
    let clock: Date?
    let perform: () -> Void

    var body: some View {
        TimelineView(.everyMinute) { timeline in
            let copy = home.copy(at: clock ?? timeline.date, timeZone: calendar.timeZone, locale: locale)
            ViewThatFits(in: .horizontal) {
                HStack(alignment: .bottom, spacing: Theme.Spacing.l) {
                    greeting(copy)
                    Spacer(minLength: 0)
                    next
                }
                VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                    greeting(copy)
                    next
                }
            }
        }
    }

    private func greeting(_ copy: HomeDashboard.Copy) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            HStack(spacing: Theme.Spacing.s) {
                if home.liveCount > 0 {
                    Circle()
                        .fill(Theme.Colors.live)
                        .frame(width: Theme.Size.liveDot, height: Theme.Size.liveDot)
                        .accessibilityHidden(true)
                }
                HomeSectionTitle(title: copy.kicker)
            }
            Text(copy.greeting)
                .huddleText(Theme.Typography.display.sized(30))
                .foregroundStyle(Theme.Colors.fg)
                .accessibilityAddTraits(.isHeader)
            Text(copy.summary)
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fgMuted)
        }
    }

    private var next: some View {
        Button(action: perform) {
            if home.nextAction == .browseRooms {
                Text(home.nextActionTitle)
            } else {
                HStack(spacing: Theme.Spacing.s) {
                    Text(home.nextActionTitle)
                    Image(systemName: "arrow.right")
                        .accessibilityHidden(true)
                }
            }
        }
        .buttonStyle(.huddle(.primary))
    }
}

struct HomeRoomGuidance: View {
    let guidance: HomeDashboard.RoomGuidance

    var body: some View {
        if guidance == .loading {
            HomeNote(text: "Loading rooms…")
        } else {
            VStack(spacing: Theme.Spacing.m) {
                Image("WaddleLogo")
                    .resizable()
                    .scaledToFit()
                    .frame(width: 72, height: 72)
                    .padding(Theme.Spacing.l)
                    .background(Theme.Colors.surface2, in: Circle())
                    .accessibilityHidden(true)
                Text("Nothing here yet")
                    .huddleText(Theme.Typography.title)
                    .foregroundStyle(Theme.Colors.fg)
                    .accessibilityAddTraits(.isHeader)
                Text("Join a room and your mentions, events and people show up here.")
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fgMuted)
            }
            .multilineTextAlignment(.center)
            .padding(Theme.Spacing.xl)
            .frame(maxWidth: .infinity)
        }
    }
}
