import SwiftUI

struct HomeTimestamp: View {
    let date: Date
    let clock: Date?

    var body: some View {
        TimelineView(.everyMinute) { timeline in
            Text(ListTimestamp.string(for: date, now: clock ?? timeline.date))
                .huddleText(Theme.Typography.timestamp)
                .foregroundStyle(Theme.Colors.fgSoft)
        }
    }
}
