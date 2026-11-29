import SwiftUI
import WaddleKit

struct HomeDirectMessages: View {
    let messages: [HomeDirectMessage]
    let clock: Date?
    let columns: Int
    let open: (ConversationID) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            HomeSectionTitle(title: "Direct messages")
            if messages.isEmpty {
                HomeNote(text: "No direct messages yet.")
            } else {
                LazyVGrid(
                    columns: Array(repeating: GridItem(.flexible(), spacing: Theme.Spacing.s), count: columns),
                    spacing: Theme.Spacing.s
                ) {
                    ForEach(messages) { dm in
                        Button { open(dm.conversation) } label: { row(dm) }
                            .buttonStyle(HomeRowStyle())
                            .accessibilityElement(children: .combine)
                            .accessibilityHint("Opens the direct message")
                    }
                }
            }
        }
    }

    private func row(_ dm: HomeDirectMessage) -> some View {
        HStack(spacing: Theme.Spacing.s) {
            PeerPresenceAvatar(
                jid: dm.id, name: dm.person.name, availability: dm.person.availability,
                size: Theme.Size.avatar, isInCall: dm.person.isInCall
            )
            .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(dm.person.name)
                    .huddleText(Theme.Typography.label.weight(dm.unread > 0 ? 700 : 600))
                    .foregroundStyle(Theme.Colors.fg)
                    .lineLimit(1)
                    .accessibilityLabel(Text(dm.accessibilityName))
                if let address = dm.disambiguatingAddress {
                    Text(address)
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgSoft)
                        .lineLimit(1)
                        .accessibilityHidden(true)
                }
                if let preview = dm.preview, !preview.isEmpty {
                    Text(preview)
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                        .lineLimit(1)
                }
                Text(PeerStatusText(availability: dm.person.availability, status: nil, isInCall: dm.person.isInCall).presenceLine)
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgSoft)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            VStack(alignment: .trailing, spacing: Theme.Spacing.xs) {
                HomeTimestamp(date: dm.lastActivity, clock: clock)
                    .huddleText(Theme.Typography.timestamp)
                    .foregroundStyle(Theme.Colors.fgSoft)
                if dm.unread > 0 {
                    UnreadBadge(count: dm.unread)
                        .accessibilityLabel(Text("\(dm.unread) unread"))
                }
            }
        }
    }
}
