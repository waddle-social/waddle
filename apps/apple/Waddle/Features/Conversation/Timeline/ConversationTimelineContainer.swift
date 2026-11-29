import SwiftUI
import WaddleKit

/// Picks between the first-load skeleton, a failed first load, the empty
/// conversation state and the message list.
struct ConversationTimelineContainer: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(AppState.self) private var app
    let conversation: ConversationID
    let header: ConversationHeaderText
    let unreadAnchorID: String?

    var body: some View {
        let timeline = session.timelines.timeline(for: conversation)
        let history = session.history.state(of: conversation)
        if !timeline.items.contains(where: \.isFeedVisible) {
            if history.hasLoadedLatest {
                ConversationEmptyState(conversation: conversation, header: header)
            } else if history.failed, !history.isLoading {
                TimelineLoadFailed {
                    Task { await session.loadLatest(conversation) }
                }
            } else {
                TimelineSkeleton(newestFirst: app.preferences.messageOrder.isNewestFirst)
            }
        } else {
            ConversationTimelineList(
                conversation: conversation,
                header: header,
                unreadAnchorID: unreadAnchorID,
                newestFirst: app.preferences.messageOrder.isNewestFirst
            )
        }
    }
}

/// The newest page could not be fetched and nothing is cached to show.
struct TimelineLoadFailed: View {
    let retry: () -> Void

    var body: some View {
        ContentUnavailableView {
            Label("Couldn't Load Messages", systemImage: "exclamationmark.bubble")
        } description: {
            Text("Check your connection and try again.")
        } actions: {
            Button("Try Again", action: retry)
                .buttonStyle(.huddle(.primary))
        }
    }
}

/// Friendly first-message prompt.
struct ConversationEmptyState: View {
    let conversation: ConversationID
    let header: ConversationHeaderText

    var body: some View {
        VStack(spacing: Theme.Spacing.m) {
            mark
            Text(header.emptyTitle)
                .huddleText(Theme.Typography.title)
                .foregroundStyle(Theme.Colors.fg)
            Text(header.emptyMessage)
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fgMuted)
        }
        .multilineTextAlignment(.center)
        .padding(Theme.Spacing.xl)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private var mark: some View {
        if conversation.isRoom {
            Image(systemName: header.isChannel ? "number" : "person.2.fill")
                .huddleText(Theme.Typography.headline)
                .foregroundStyle(Theme.Colors.actionText)
                .frame(width: Theme.Size.emptyMark, height: Theme.Size.emptyMark)
                .background(Circle().fill(Theme.Colors.actionSubtle))
                .accessibilityHidden(true)
        } else {
            JIDAvatar(jid: conversation.jid, size: Theme.Size.emptyMark)
        }
    }
}

/// Placeholder rows while the newest page loads, at the end the newest
/// messages will appear.
struct TimelineSkeleton: View {
    var newestFirst = false
    private let lineWidths: [CGFloat] = [180, 240, 120, 210, 160, 230]

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.l) {
            if !newestFirst {
                Spacer(minLength: 0)
            }
            ForEach(lineWidths.indices, id: \.self) { index in
                HStack(alignment: .top, spacing: Theme.Spacing.m) {
                    Circle()
                        .frame(width: Theme.Size.avatar, height: Theme.Size.avatar)
                    VStack(alignment: .leading, spacing: WaddleTokens.Spacing.s1Half) {
                        Capsule().frame(width: 90, height: WaddleTokens.Spacing.s2Half)
                        Capsule().frame(width: lineWidths[index], height: WaddleTokens.Spacing.s2Half)
                    }
                }
            }
            if newestFirst {
                Spacer(minLength: 0)
            }
        }
        .foregroundStyle(Theme.Colors.surface2)
        .padding(Theme.Spacing.l)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .leading)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text("Loading messages"))
    }
}
