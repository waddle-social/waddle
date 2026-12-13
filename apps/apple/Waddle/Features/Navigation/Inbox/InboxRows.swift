import SwiftUI
import WaddleKit

/// One room in the Inbox: its name and count, then its unread messages and
/// the threads with unread replies.
struct InboxRoomCard: View {
    @Environment(SessionCoordinator.self) private var session
    @State private var markingRead = false
    @State private var readFailed = false
    let group: UnreadOverviewGroup
    let onOpenRoom: () -> Void
    let onOpenThread: (ThreadKey) -> Void
    let openImage: (MediaGallery.Image.ID) -> Void

    var body: some View {
        // Section lets the scroll view's lazy stack lay out each message
        // independently, even when one room spans several screens.
        Section {
            if group.unread > 0, group.preview == .unavailable {
                cardRow(isLast: group.threads.isEmpty) { unavailablePreview }
            }
            ForEach(group.messages, id: \.presentationID) { item in
                cardRow(isLast: group.threads.isEmpty && item.presentationID == group.messages.last?.presentationID) {
                    InboxMessageRow(item: item, onOpen: onOpenRoom, openImage: openImage)
                }
                .id(item.presentationID)
            }
            ForEach(group.threads) { thread in
                cardRow {
                    InboxThreadRow(thread: thread) { onOpenThread(thread.key) }
                }
                let lastThread = thread.key == group.threads.last?.key
                if thread.preview == .unavailable {
                    unavailablePreview
                        .padding(.leading, Theme.Spacing.xl)
                        .modifier(InboxCardSurface(bottom: lastThread))
                }
                ForEach(thread.messages, id: \.presentationID) { item in
                    InboxMessageRow(item: item, isThreadReply: true, onOpen: { onOpenThread(thread.key) }, openImage: openImage)
                        .modifier(InboxCardSurface(bottom: lastThread && item.presentationID == thread.messages.last?.presentationID))
                        .id(item.presentationID)
                }
            }
        } header: {
            header.modifier(InboxCardSurface(top: true, bottom: group.unread == 0 && group.threads.isEmpty))
        } footer: {
            Color.clear.frame(height: Theme.Spacing.l)
        }
    }

    private func cardRow(isLast: Bool = false, @ViewBuilder content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            HuddleDivider()
            content()
        }
        .modifier(InboxCardSurface(bottom: isLast))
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
            Button("Mark read") {
                markingRead = true
                Task { [session] in
                    defer { markingRead = false }
                    do {
                        try await session.markRoomAndDiscussionsRead(group.room)
                    } catch {
                        readFailed = true
                    }
                }
            }
            .buttonStyle(.huddle(size: .small))
            .accessibilityLabel(Text("Mark \(group.title) and its discussions as read"))
            .help("Mark this room and its discussions as read")
            .disabled(markingRead || session.connection != .online)
            .alert("Couldn't mark this room as read", isPresented: $readFailed) {
                Button("OK", role: .cancel) {}
            } message: {
                Text("Refresh your Inbox and try again.")
            }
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

/// Joins independently laid-out rows into one card without drawing borders
/// or shadows along the edges where two rows meet.
private struct InboxCardSurface: ViewModifier {
    var top = false
    var bottom = false

    func body(content: Content) -> some View {
        let radius = Theme.Radius.card
        let shape = UnevenRoundedRectangle(
            topLeadingRadius: top ? radius : 0, bottomLeadingRadius: bottom ? radius : 0,
            bottomTrailingRadius: bottom ? radius : 0, topTrailingRadius: top ? radius : 0
        )
        let bleed: CGFloat = 4
        content
            .frame(maxWidth: .infinity, alignment: .leading)
            .background {
                Color.clear
                    .huddleSurface(.card, in: shape)
                    .padding(.top, top ? 0 : -bleed)
                    .padding(.bottom, bottom ? 0 : -bleed)
            }
            .clipShape(shape)
            .environment(\.huddleGround, Theme.Colors.surface)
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
