import SwiftUI
import WaddleKit

struct HomeActivity: View {
    let cards: [HomeActivityCard]
    let liveCount: Int
    let now: Date
    let width: CGFloat
    let perform: (HomeDashboard.Action) -> Void
    let end: (HomeActivityCard.EndAction) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.m) {
            HStack {
                HomeSectionTitle(title: "Happening now", color: Theme.Colors.liveText)
                Spacer(minLength: Theme.Spacing.s)
                if liveCount > 0 {
                    Text(liveCount == 1 ? "1 live conversation" : "\(liveCount) live conversations")
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                }
            }
            LazyVGrid(columns: columns, alignment: .leading, spacing: Theme.Spacing.m) {
                ForEach(cards) { card in
                    HomeActivityTile(card: card, now: now, perform: perform, end: end)
                }
            }
        }
    }
    private var columns: [GridItem] {
        let gap = Theme.Spacing.m
        let fitting = Int((width + gap) / (220 + gap))
        return Array(repeating: GridItem(.flexible(), spacing: gap), count: max(1, min(cards.count, fitting)))
    }
}

private struct HomeActivityTile: View {
    let card: HomeActivityCard
    let now: Date
    let perform: (HomeDashboard.Action) -> Void
    let end: (HomeActivityCard.EndAction) -> Void

    var body: some View {
        HuddleCard(isLive: card.isLive) {
            HStack(spacing: Theme.Spacing.xs) {
                if let symbol {
                    Image(systemName: symbol)
                        .accessibilityHidden(true)
                }
                Text(card.kicker).lineLimit(1)
            }
            .huddleText(Theme.Typography.sidebarSection)
            .foregroundStyle(card.isLive ? Theme.Colors.liveText : Theme.Colors.fgSoft)
            Text(card.title)
                .huddleText(Theme.Typography.title)
                .foregroundStyle(Theme.Colors.fg)
                .lineLimit(1)
                .accessibilityAddTraits(.isHeader)
            if let detail = card.detail {
                Text(detail)
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .lineLimit(2)
            }
            if card.conversation.isRoom, !card.people.isEmpty {
                HStack(spacing: -Theme.Spacing.xs) {
                    ForEach(card.people.prefix(LiveCallsList.maxFaces)) { person in
                        CallPersonAvatar(name: person.name, jid: person.jid, size: 20)
                            .padding(WaddleTokens.BorderWidth.strong)
                            .background(Theme.Colors.surface, in: Circle())
                    }
                }
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(Text(card.people.map(\.name).formatted(.list(type: .and))))
            }
            HStack(alignment: .bottom) {
                controls
                if let lastActivity = card.lastActivity {
                    Spacer(minLength: Theme.Spacing.xs)
                    Text(ListTimestamp.string(for: lastActivity, now: now))
                        .huddleText(Theme.Typography.timestamp)
                        .foregroundStyle(Theme.Colors.fgSoft)
                }
            }
            .padding(.top, Theme.Spacing.xs)
        }
        .frame(maxHeight: .infinity, alignment: .topLeading)
    }

    private var symbol: String? {
        if case .answer = card.action { return "phone.arrow.down.left" }
        if card.isLive { return card.hasVideo ? "video" : "phone" }
        return nil
    }

    private var controls: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: Theme.Spacing.s) { buttons }
            VStack(alignment: .leading, spacing: Theme.Spacing.s) { buttons }
        }
    }

    @ViewBuilder private var buttons: some View {
        Button(card.actionTitle) { perform(card.action) }
            .buttonStyle(.huddle(card.isLive ? .live : .secondary, size: .small))
            .accessibilityLabel(Text("\(card.actionTitle) \(card.title)"))
        if let action = card.endAction {
            Button(action.title) { end(action) }
                .buttonStyle(.huddle(.danger, size: .small))
                .accessibilityLabel(Text("\(action.title), \(card.title)"))
        }
    }
}
