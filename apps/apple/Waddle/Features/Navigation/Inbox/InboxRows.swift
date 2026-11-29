import SwiftUI
import WaddleKit

/// One room in the Inbox: its name and count, then its unread messages and
/// the threads with unread replies.
struct InboxRoomCard: View {
    @Environment(SessionCoordinator.self) private var session
    let group: UnreadOverviewGroup
    let onOpenRoom: () -> Void
    let onOpenThread: (ThreadKey) -> Void
    let openImage: (MediaGallery.Image.ID) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if group.unread > 0, group.preview == .unavailable {
                HuddleDivider()
                unavailablePreview
            }
            ForEach(group.messages, id: \.presentationID) { item in
                HuddleDivider()
                InboxMessageRow(item: item, onOpen: onOpenRoom, openImage: openImage)
            }
            ForEach(group.threads) { thread in
                HuddleDivider()
                InboxThreadRow(thread: thread) { onOpenThread(thread.key) }
                if thread.preview == .unavailable {
                    unavailablePreview
                        .padding(.leading, Theme.Spacing.xl)
                }
                ForEach(thread.messages, id: \.presentationID) { item in
                    InboxMessageRow(item: item, isThreadReply: true, onOpen: { onOpenThread(thread.key) }, openImage: openImage)
                }
            }
        }
        .huddleSurface(.card, radius: Theme.Radius.card)
        .clipShape(RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
        .environment(\.huddleGround, Theme.Colors.surface)
    }

    private var unavailablePreview: some View {
        Text("Message previews unavailable.")
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
            .padding(.horizontal, Theme.Spacing.l)
            .padding(.vertical, Theme.Spacing.m)
    }

    private var header: some View {
        HStack(spacing: Theme.Spacing.s) {
            Image(systemName: session.directory.channel(for: group.room).map { ChannelSymbol.name(for: $0) } ?? "number")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(Theme.Colors.fgSoft)
                .accessibilityHidden(true)
            Text(group.title)
                .huddleText(Theme.Typography.author)
                .foregroundStyle(Theme.Colors.fg)
                .lineLimit(1)
            UnreadBadge(count: group.unread, isMention: group.mentionsMe)
            Spacer(minLength: Theme.Spacing.s)
            Button("Open", action: onOpenRoom)
                .buttonStyle(.huddle(size: .small))
                .accessibilityLabel(Text("Open \(group.title)"))
        }
        .padding(.leading, Theme.Spacing.l)
        .padding(.trailing, Theme.Spacing.s)
        .padding(.vertical, Theme.Spacing.xs)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(Text(InboxCopy.groupLabel(group)))
    }
}

/// An unread thread inside a room: its title and unread count.
struct InboxThreadRow: View {
    let thread: UnreadOverviewThread
    let onOpen: () -> Void

    var body: some View {
        Button(action: onOpen) {
            HStack(spacing: Theme.Spacing.s) {
                Image(systemName: "bubble.left.and.text.bubble.right")
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(Theme.Colors.fgSoft)
                    .accessibilityHidden(true)
                Text(thread.title)
                    .huddleText(Theme.Typography.label)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .lineLimit(1)
                Spacer(minLength: Theme.Spacing.xs)
                UnreadBadge(count: thread.unread)
            }
            .padding(.horizontal, Theme.Spacing.l)
            .padding(.top, Theme.Spacing.m)
            .padding(.bottom, Theme.Spacing.xs)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text(InboxCopy.threadLabel(thread)))
        .accessibilityAddTraits(.isButton)
    }
}
