import SwiftUI
import WaddleKit

struct HomeAttention: View {
    let rooms: [HomeRoom]
    let open: (ConversationID) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            HomeSectionTitle(title: "Needs someone like you")
            ForEach(rooms) { room in
                Button { open(room.conversation) } label: {
                    HStack(spacing: Theme.Spacing.m) {
                        AvatarView(name: room.title, size: Theme.Size.avatar)
                        VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                            Text(room.title)
                                .huddleText(Theme.Typography.label)
                                .foregroundStyle(Theme.Colors.fg)
                                .lineLimit(1)
                            if let preview = room.preview {
                                Text(preview)
                                    .huddleText(Theme.Typography.caption)
                                    .foregroundStyle(Theme.Colors.fgMuted)
                                    .lineLimit(1)
                            }
                            Text(room.waiting)
                                .huddleText(Theme.Typography.caption)
                                .foregroundStyle(Theme.Colors.goldText)
                        }
                        Spacer(minLength: 0)
                        Text("Open")
                            .huddleText(Theme.Typography.button)
                            .foregroundStyle(Theme.Colors.actionText)
                            .accessibilityHidden(true)
                    }
                }
                .buttonStyle(HomeRowStyle(accent: Theme.Colors.gold))
                .accessibilityElement(children: .combine)
                .accessibilityHint("Opens the room")
            }
        }
    }
}
