import SwiftUI
import WaddleKit

struct HomeHero: View {
    let home: HomeDashboard
    let perform: () -> Void

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .bottom, spacing: Theme.Spacing.l) {
                greeting
                Spacer(minLength: 0)
                next
            }
            VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                greeting
                next
            }
        }
    }

    private var greeting: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            HStack(spacing: Theme.Spacing.s) {
                if home.liveCount > 0 {
                    Circle()
                        .fill(Theme.Colors.live)
                        .frame(width: Theme.Size.liveDot, height: Theme.Size.liveDot)
                        .accessibilityHidden(true)
                }
                HomeSectionTitle(title: home.kicker)
            }
            Text(home.greeting)
                .huddleText(Theme.Typography.display.sized(30))
                .foregroundStyle(Theme.Colors.fg)
                .accessibilityAddTraits(.isHeader)
            Text(home.summary)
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
