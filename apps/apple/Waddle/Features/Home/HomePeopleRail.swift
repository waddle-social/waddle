import SwiftUI
import WaddleKit

struct HomePeopleRail: View {
    let people: HomePeople
    @Binding var query: String
    @Binding var showsAway: Bool
    let message: (BareJID) -> Void

    var body: some View {
        let groups = people.matching(query)
        LazyVStack(alignment: .leading, spacing: Theme.Spacing.m) {
            TextField("Find people", text: $query)
                .textFieldStyle(.plain)
                .huddleField()
                .accessibilityLabel("Find people")
            HStack(spacing: Theme.Spacing.s) {
                Circle()
                    .fill(Theme.Colors.live)
                    .frame(width: Theme.Size.liveDot, height: Theme.Size.liveDot)
                    .accessibilityHidden(true)
                HomeSectionTitle(title: "In a huddle · \(groups.huddle.count)", color: Theme.Colors.liveText)
            }
            rows(groups.huddle, empty: "Nobody is in a huddle right now. Start one.")
            HomeSectionTitle(title: "Around · \(groups.around.count)")
            rows(groups.around, empty: "Nobody around right now.")
            Button {
                showsAway.toggle()
            } label: {
                HStack(spacing: Theme.Spacing.xs) {
                    Image(systemName: showsAway ? "chevron.down" : "chevron.right")
                        .huddleText(Theme.Typography.sidebarSection)
                        .foregroundStyle(Theme.Colors.fgSoft)
                        .accessibilityHidden(true)
                    HomeSectionTitle(title: "Away and offline · \(groups.away.count)")
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
                .huddleTouchTarget()
            }
            .buttonStyle(.plain)
            .accessibilityValue(showsAway ? "Expanded" : "Collapsed")
            if showsAway {
                ForEach(groups.away) { person in personRow(person) }
            }
            if !groups.bots.isEmpty {
                HomeSectionTitle(title: "Bots · \(groups.bots.count)")
                ForEach(groups.bots) { bot in
                    HStack(spacing: Theme.Spacing.s) {
                        JIDAvatar(jid: bot.jid, name: bot.displayName, size: Theme.Size.rowAvatar)
                            .accessibilityHidden(true)
                        Text(bot.displayName)
                            .huddleText(Theme.Typography.label)
                            .foregroundStyle(Theme.Colors.fg)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder private func rows(_ people: [Person], empty: String) -> some View {
        if people.isEmpty {
            Text(query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? empty : "No matches.")
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(Theme.Colors.fgMuted)
        } else {
            LazyVStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                ForEach(people) { person in personRow(person) }
            }
        }
    }

    private func personRow(_ person: Person) -> some View {
        let status = person.isInCall ? PeerStatusText.inACall
            : PeerStatusText(availability: person.availability, status: person.status).presenceLine
        return Button {
            message(person.jid)
        } label: {
            NavigationRowChrome {
                HStack(spacing: Theme.Spacing.s) {
                    PeerPresenceAvatar(
                        jid: person.jid, name: person.name, availability: person.availability,
                        size: Theme.Size.rowAvatar, isInCall: person.isInCall
                    )
                    VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                        Text(person.name)
                            .huddleText(Theme.Typography.label)
                            .foregroundStyle(Theme.Colors.fg)
                            .lineLimit(1)
                        Text(status)
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(person.isInCall ? Theme.Colors.liveText : Theme.Colors.fgMuted)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 0)
                    Image(systemName: "bubble.left")
                        .foregroundStyle(Theme.Colors.fgSoft)
                }
                .padding(.vertical, Theme.Spacing.xs)
            }
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text("Message \(person.name), \(status)"))
        .accessibilityAddTraits(.isButton)
        .help("Message \(person.name)")
    }
}
