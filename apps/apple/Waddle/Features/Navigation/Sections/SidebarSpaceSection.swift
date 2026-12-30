import SwiftUI
import WaddleKit

/// One disclosure row and, while open, its rooms and discussions.
struct SidebarSpaceSection: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    let group: SidebarRoomGroups.Group
    @Binding var isExpanded: Bool
    let createRoom: (() -> Void)?

    var body: some View {
        if group.hasTitle {
            header
        }
        if isExpanded || !group.hasTitle {
            if let bannerURL = group.bannerURL {
                SpaceBanner(url: bannerURL)
                    .navigationListRow(top: Theme.Spacing.xxs)
            }
            if group.rooms.isEmpty {
                SidebarEmptyRoomsRow(leadingIndent: Theme.Spacing.l)
            }
            ForEach(group.rooms) { room in
                ChannelNavigationRow(
                    channel: room.channel, style: .sidebar,
                    huddleParticipantCount: room.huddleParticipantCount,
                    leadingIndent: Theme.Spacing.s,
                    onSidebarOpen: {
                        if room.selectionAction(selected: navigation.selection, in: session) == .openAndJoin {
                            Task { await session.joinLiveRoomCall(in: room.id, waitingForOccupancy: true) }
                        }
                    }
                )
                ForEach(room.threads) { thread in
                    SidebarDiscussionRow(thread: thread)
                }
            }
        }
    }

    private var header: some View {
        HStack(spacing: Theme.Spacing.xxs) {
            Button {
                isExpanded.toggle()
            } label: {
                NavigationRowChrome {
                    HStack(spacing: Theme.Spacing.s) {
                        Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                            .font(.caption.weight(.semibold))
                            .frame(width: Theme.Spacing.m)
                            .accessibilityHidden(true)
                        SpaceCategoryTitle(name: group.title, count: group.rooms.count, avatarURL: group.avatarURL)
                        if !isExpanded {
                            activity
                        }
                    }
                    .foregroundStyle(Theme.Colors.fgMuted)
                }
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text(group.title))
            .accessibilityValue(Text(accessibilityValue))
            .accessibilityAddTraits(.isHeader)
            if let createRoom {
                HuddleIconButton(
                    group.space == nil ? "Create standalone room" : "Create room in \(group.title)",
                    symbol: "plus", side: NavigationIconLabel.target, action: createRoom
                )
                .foregroundStyle(Theme.Colors.fgSoft)
            }
        }
        .navigationListRow(top: Theme.Spacing.s)
    }

    @ViewBuilder
    private var activity: some View {
        SidebarHuddleCount(count: group.activity.huddleParticipantCount)
            .accessibilityHidden(true)
        switch group.activity.badge {
        case let .mentions(count):
            UnreadBadge(count: count, isMention: true).accessibilityHidden(true)
        case let .unread(count):
            UnreadBadge(count: count).accessibilityHidden(true)
        case .activity:
            Circle()
                .fill(Theme.Colors.gold)
                .frame(width: Theme.Size.liveDot, height: Theme.Size.liveDot)
                .accessibilityHidden(true)
        case nil:
            EmptyView()
        }
    }

    private var accessibilityValue: String {
        var parts = [isExpanded ? "Expanded" : "Collapsed", group.rooms.count == 1 ? "1 room" : "\(group.rooms.count) rooms"]
        if !isExpanded {
            let activity = group.activity
            if activity.huddleParticipantCount > 0 {
                parts.append(SidebarHuddleCount.description(for: activity.huddleParticipantCount))
            }
            switch activity.badge {
            case let .mentions(count): parts.append(count == 1 ? "1 mention" : "\(count) mentions")
            case let .unread(count): parts.append("\(count) unread")
            case .activity: parts.append("Active")
            case nil: break
            }
        }
        return parts.joined(separator: ", ")
    }
}

struct SidebarHuddleCount: View {
    let count: Int

    var body: some View {
        if count > 0 {
            HStack(spacing: Theme.Spacing.xxs) {
                CallBadge()
                Text(count.formatted())
                    .huddleText(Theme.Typography.badge)
                    .foregroundStyle(Theme.Colors.liveText)
                    .monospacedDigit()
            }
            .fixedSize()
        }
    }

    static func description(for count: Int) -> String {
        count == 1 ? "1 person in a huddle" : "\(count) people in huddles"
    }
}

private struct SidebarDiscussionRow: View {
    @Environment(NavigationModel.self) private var navigation
    let thread: SidebarRoomGroups.Thread

    var body: some View {
        Button {
            let conversation = ConversationID.room(thread.key.room)
            navigation.open(conversation)
            navigation.openThread(thread.key.threadID, in: conversation, usesInspector: true)
        } label: {
            NavigationRowChrome {
                NavigationRowLabel(title: title, isEmphasised: thread.unread > 0) {
                    Image(systemName: "bubble.left.and.text.bubble.right")
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(Theme.Colors.fgSoft)
                } trailing: {
                    HStack(spacing: Theme.Spacing.xs) {
                        if thread.replyCount > 0 {
                            Text(thread.replyCount.formatted())
                                .huddleText(Theme.Typography.caption)
                                .foregroundStyle(Theme.Colors.fgMuted)
                                .monospacedDigit()
                        }
                        UnreadBadge(count: thread.unread, isMention: true)
                    }
                    .accessibilityHidden(true)
                }
                .padding(.leading, Theme.Spacing.l + Theme.Spacing.m)
            }
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text("Discussion \(thread.title)"))
        .accessibilityValue(Text(accessibilityValue))
        .navigationListRow()
    }

    private var title: String {
        thread.title.count > 28 ? String(thread.title.prefix(28)) + "…" : thread.title
    }

    private var accessibilityValue: String {
        let replies = thread.replyCount == 1 ? "1 reply" : "\(thread.replyCount) replies"
        return thread.unread > 0 ? "\(replies), \(thread.unread) unread" : replies
    }
}

/// A server's title, the strongest in a navigation list: a tinted initial
/// tile, the domain in the display weight, and a quiet mono line saying
/// whose it is.
struct ServerSwitcher: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(AppState.self) private var app
    let domains: [String]
    let shown: String
    let own: String

    var body: some View {
        Menu {
            ForEach(domains, id: \.self) { domain in
                Button {
                    app.preferences.activeServer = domain
                } label: {
                    let title = session.serverName(for: domain) ?? domain
                    if domain == shown {
                        Label(title, systemImage: "checkmark")
                    } else {
                        Text(title)
                    }
                }
            }
        } label: {
            ServerHeading(domain: shown, own: shown == own)
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .accessibilityHint(Text("Switch server"))
    }
}

/// "N unread on other servers", under the switcher of the one-server-at-a-time view.
struct ElsewhereLine: View {
    let count: Int

    var body: some View {
        if count > 0 {
            Text("\(count) unread on other servers")
                .font(.system(.caption, design: .monospaced))
                .foregroundStyle(Theme.Colors.fgMuted)
                .padding(.horizontal, Theme.Spacing.m)
                .accessibilityLabel(Text("\(count) unread on other servers"))
        }
    }
}

struct ServerHeading: View {
    @Environment(SessionCoordinator.self) private var session
    let domain: String
    let own: Bool

    /// The name the server gives itself, else its domain.
    private var title: String { session.serverName(for: domain) ?? domain }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.s) {
                Text(String(title.prefix(1)).uppercased())
                    .font(.system(size: 12, weight: .bold))
                    .foregroundStyle(tint)
                    .frame(width: 22, height: 22)
                    .background(tint.opacity(0.2), in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                    .alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
                    .accessibilityHidden(true)
                Text(title)
                    .font(.system(size: 15, weight: .heavy))
                    .foregroundStyle(Theme.Colors.fg)
                    .lineLimit(1)
                Text(title == domain ? (own ? "your server" : "remote") : domain)
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            Divider().overlay(Theme.Colors.border)
        }
        .padding(.horizontal, Theme.Spacing.xs)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(Text("\(own ? "Your server" : "Server") \(title)"))
        .accessibilityAddTraits(.isHeader)
        .navigationListRow(top: Theme.Spacing.m)
        .task(id: domain) { await session.loadServerName(for: domain) }
    }

    /// A stable tint per name, so neighbouring servers are told apart at a glance.
    private var tint: Color {
        let tints = [Theme.Colors.actionText, Theme.Colors.gold, Theme.Colors.liveText, Theme.Colors.success]
        let hash = domain.lowercased().unicodeScalars.reduce(0) { ($0 &* 31 &+ Int($1.value)) & 0x7fff_ffff }
        return tints[hash % tints.count]
    }
}

/// A Space's title, the category over its channels: the name, a hairline
/// rule, and how many channels sit under it.
struct SpaceCategoryTitle: View {
    let name: String
    let count: Int
    var avatarURL: URL?

    var body: some View {
        HStack(spacing: Theme.Spacing.s) {
            SpaceTile(name: name, avatarURL: avatarURL)
            Text(name)
                .huddleText(Theme.Typography.sidebarSection)
                .foregroundStyle(Theme.Colors.fg)
                .lineLimit(1)
                .layoutPriority(1)
            Rectangle().fill(Theme.Colors.border).frame(height: 1)
            Text(count.formatted())
                .font(.system(.caption2, design: .monospaced))
                .foregroundStyle(Theme.Colors.fgMuted)
                .monospacedDigit()
                // The name and the rule give way before the count does.
                .fixedSize()
        }
    }
}

/// The banner a Space's owner published, a wide strip over its channels
/// while the Space is open. Nothing shows until it has loaded.
struct SpaceBanner: View {
    let url: URL

    var body: some View {
        RemoteImageDataView(url: url) { phase in
            if case let .success(data) = phase {
                Color.clear
                    .aspectRatio(16.0 / 5.0, contentMode: .fit)
                    .overlay {
                        AnimatedImageView(data: data, maxPixelSize: 960)
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .accessibilityHidden(true)
            }
        }
    }
}

/// A Space's avatar when its owner published one, else its generated tile.
struct SpaceTile: View {
    let name: String
    let avatarURL: URL?

    var body: some View {
        if let avatarURL {
            RemoteImageDataView(url: avatarURL) { phase in
                switch phase {
                case let .success(data):
                    AnimatedImageView(data: data, maxPixelSize: 72)
                        .frame(width: 18, height: 18)
                        .clipShape(RoundedRectangle(cornerRadius: 5, style: .continuous))
                        .accessibilityHidden(true)
                case .failure, .empty:
                    GeneratedTile(name: name, size: 18, radius: 5, fontSize: 11)
                }
            }
        } else {
            GeneratedTile(name: name, size: 18, radius: 5, fontSize: 11)
        }
    }
}

/// The tile a Space shows until it has an image of its own: its first letter
/// on one of four tints chosen by the name, so neighbours tell apart.
struct GeneratedTile: View {
    let name: String
    let size: CGFloat
    let radius: CGFloat
    let fontSize: CGFloat

    var body: some View {
        Text(String(name.trimmingCharacters(in: .whitespaces).prefix(1)).uppercased())
            .font(.system(size: fontSize, weight: .bold))
            .foregroundStyle(tint)
            .frame(width: size, height: size)
            .background(tint.opacity(0.2), in: RoundedRectangle(cornerRadius: radius, style: .continuous))
            .accessibilityHidden(true)
    }

    private var tint: Color {
        let tints = [Theme.Colors.actionText, Theme.Colors.gold, Theme.Colors.liveText, Theme.Colors.success]
        let hash = name.lowercased().unicodeScalars.reduce(0) { ($0 &* 31 &+ Int($1.value)) & 0x7fff_ffff }
        return tints[hash % tints.count]
    }
}
