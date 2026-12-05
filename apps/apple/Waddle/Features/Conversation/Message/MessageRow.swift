import SwiftUI
import WaddleKit

/// A feed row: optional day separator and unread divider, then the
/// message itself.
///
/// The conversation supplies its gallery in the environment. Other
/// callers may provide a stable gallery action when constructing the row.
struct MessageRow: View {
    let entry: TimelineFeedEntry
    var showsThreadChip = true
    private let openImage: ((MediaGallery.Image.ID) -> Void)?

    init(entry: TimelineFeedEntry, showsThreadChip: Bool = true, openImage: ((MediaGallery.Image.ID) -> Void)? = nil) {
        self.entry = entry
        self.showsThreadChip = showsThreadChip
        self.openImage = openImage
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            separators
            message
        }
    }

    @ViewBuilder
    var separators: some View {
        if let day = entry.daySeparator {
            TimelineDaySeparator(day: day)
        }
        if let edge = entry.unreadDivider {
            TimelineUnreadDivider(edge: edge)
        }
    }

    @ViewBuilder
    var message: some View {
        // Some lists lay out separators and the message separately.
        if let openImage {
            messageContent.modifier(MessageRowImageOpening(action: openImage))
        } else {
            messageContent
        }
    }

    @ViewBuilder
    private var messageContent: some View {
        if entry.item.callAnchor != nil, entry.item.tombstone == nil {
            // The room's announcement of a call is a card, not a message from anyone.
            CallAnchorRow(item: entry.item)
        } else {
            MessageRowFocusReader(entry: entry, showsThreadChip: showsThreadChip)
        }
    }
}

/// A message is drawn in three steps, so that a change costs a loaded row
/// as little as it can (#3084): this view follows the keyboard focus and
/// the highlight, `MessageRowResolver` follows the stores, and
/// `MessageRowContent` draws. Each of the last two is skipped when what it
/// is given is equal to what it had.
private struct MessageRowFocusReader: View {
    @Environment(MessageActionModel.self) private var actions

    let entry: TimelineFeedEntry
    let showsThreadChip: Bool

    var body: some View {
        MessageRowResolver(
            entry: entry, showsThreadChip: showsThreadChip, focus: MessageRowFocus(of: entry, in: actions)
        )
        .equatable()
    }
}

/// Reads the stores for one row. Its body is all that runs when presence,
/// a name or a pin changes somewhere; the row is drawn again only if its
/// own inputs came out different.
private struct MessageRowResolver: View, Equatable {
    @Environment(SessionCoordinator.self) private var session
    @Environment(AppState.self) private var app
    @Environment(MessageActionModel.self) private var actions

    let entry: TimelineFeedEntry
    let showsThreadChip: Bool
    let focus: MessageRowFocus

    // Spelled out: the private environment above would make the synthesized
    // memberwise initializer private.
    init(entry: TimelineFeedEntry, showsThreadChip: Bool, focus: MessageRowFocus) {
        self.entry = entry
        self.showsThreadChip = showsThreadChip
        self.focus = focus
    }

    nonisolated static func == (lhs: MessageRowResolver, rhs: MessageRowResolver) -> Bool {
        lhs.entry == rhs.entry && lhs.showsThreadChip == rhs.showsThreadChip && lhs.focus == rhs.focus
    }

    var body: some View {
        let _ = session.performanceSignposts.emit(.resolveMessageRow)
        MessageRowContent(
            inputs: .resolve(
                entry, showsThreadChip: showsThreadChip, focus: focus, session: session, actions: actions,
                isCompact: app.preferences.compactMessages
            )
        )
        .equatable()
    }
}

/// The message: avatar gutter, header, content, and its actions. Drawn
/// from `inputs` alone: its body reads no store, and uses the session and
/// the action model only to act.
private struct MessageRowContent: View, Equatable {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.openURL) private var openURL
    @Environment(\.timelineOpenImage) private var imageOpening
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// The pointer is over the row (iPad with a pointer too; touch never
    /// hovers). The row's only hover state.
    @State private var isHovering = false
    @State private var bodyLayout = MessageBodyPresentationMemo()
    @State private var attachmentToOpen: MessageMedia.Attachment.ID?
    private var placement = ConversationInspectorPlacement()

    let inputs: MessageRowInputs

    // Spelled out: the private stored state above would make the synthesized
    // memberwise initializer private, out of reach of `MessageRowResolver`.
    init(inputs: MessageRowInputs) {
        self.inputs = inputs
    }

    nonisolated static func == (lhs: MessageRowContent, rhs: MessageRowContent) -> Bool {
        lhs.inputs == rhs.inputs
    }

    private var entry: TimelineFeedEntry { inputs.entry }
    private var item: TimelineItem { inputs.item }
    private var showsThreadChip: Bool { inputs.showsThreadChip }
    private var isKeyboardFocused: Bool { inputs.focus.isKeyboardFocused }
    private var isCompact: Bool { inputs.isCompact }
    private var avatarSize: CGFloat { isCompact ? Theme.Size.rowAvatar : Theme.Size.avatar }

    var body: some View {
        let _ = session.performanceSignposts.emit(.drawMessageRow)
        let media = MessageMedia(item: item, decision: inputs.mediaDecision)
        let loadMedia = { session.loadRemoteMedia(for: item) }
        let author = inputs.author
        let available = MessageActions.available(for: item, in: inputs.actionContext)
        let menu = MessageContextMenu(
            item: item, media: media, available: available, session: session, actions: actions, perform: perform,
            openURL: openURL, openEncryptedAttachment: openEncryptedAttachment
        )
        let presentation = bodyLayout.presentation(for: item, in: inputs.bodyContext)
        let openRoom: (BareJID) -> Void = { MessageRoomLinks.open($0, using: navigation, channels: session.directory.channels) }
        HStack(alignment: .top, spacing: isCompact ? Theme.Spacing.s : Theme.Spacing.m) {
            gutter(author: author)
                .frame(width: avatarSize, alignment: .trailing)
            VStack(alignment: .leading, spacing: contentSpacing) {
                if entry.startsGroup {
                    MessageRowHeader(
                        author: author,
                        item: item,
                        topSlop: topPadding,
                        bottomSlop: contentSpacing
                    ) {
                        openProfile(author)
                    }
                }
                MessageRowBody(
                    entry: entry,
                    presentation: presentation,
                    showsThreadChip: showsThreadChip,
                    media: media,
                    openThread: openThread,
                    openImage: openImage, openRoom: openRoom, menu: menu, attachmentToOpen: $attachmentToOpen
                )
                ForEach(item.safetyScoreMarkers) { row in
                    MessageSafetyScoresButton(row: row) {
                        actions.showSafetyScores(for: item)
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.horizontal, Theme.Spacing.l)
        .padding(.top, topPadding)
        .padding(.bottom, Theme.Spacing.xxs)
        .background(rowSurface)
        .padding(.horizontal, Theme.Spacing.s)
        .overlay(alignment: .topTrailing) {
            MessageRowToolbar(
                item: item, context: inputs.actionContext, isRowHovered: isHovering,
                isKeyboardFocused: isKeyboardFocused, perform: perform
            )
        }
        .animation(reduceMotion ? nil : .easeOut(duration: 0.3), value: inputs.focus.isHighlighted)
        .contentShape(Rectangle())
        #if os(iOS)
        .contentShape(.contextMenuPreview, RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous))
        // A tap on a post with replies opens its thread. Attached with
        // `gesture`, not `simultaneousGesture`, so a child control (link,
        // image, reaction, reply quote, link card, avatar, name, reply
        // card) takes its own tap alone; scrolls and the context menu's
        // long press never end a tap.
        .gesture(TapGesture().onEnded { openThread() }, including: opensThreadOnTap ? .all : .subviews)
        #endif
        .onHover { isHovering = $0 }
        .onDisappear { actions.releaseToolbar(of: item.presentationID) }
        .contextMenu { menu }
        .modifier(MessageRowAccessibility(
            label: MessageAccessibilityText.label(
                for: item, media: media, authorName: author.name, thread: entry.thread, insideThread: actions.isThread,
                time: item.sentAt.formatted(date: .omitted, time: .shortened)
            ),
            actions: MessageAccessibilityActions(
                item: item, media: media, available: available, perform: perform, opensThreadOnActivate: opensThreadOnTap,
                authorName: author.name, openThread: openThread,
                hasSubThreadLink: entry.replyCount > 0 && item.threadTarget(inside: actions.thread) != nil,
                openProfile: { openProfile(author) }, openImage: openImage, openEncryptedAttachment: openEncryptedAttachment,
                roomActions: presentation?.roomLinks.actions ?? [], openRoom: openRoom
            ),
            media: media, loadMedia: loadMedia, isKeyboardFocused: isKeyboardFocused,
            hasInlineControls: media.attachments.contains { $0.presentation.hasInlineControls }
        ))
    }

    private func openImage(_ source: MediaGallery.Source) {
        imageOpening?.open(.init(row: entry.id, source: source))
    }

    private func openEncryptedAttachment(_ id: MessageMedia.Attachment.ID) {
        attachmentToOpen = id
    }

    private func perform(_ action: MessageAction) {
        actions.perform(action, on: item, session: session, openThread: openThread)
    }

    /// Touch only, and never inside the thread view, where a reply's
    /// sub-thread opens from its own link.
    private var opensThreadOnTap: Bool {
        #if os(iOS)
        return showsThreadChip && entry.replyCount > 0
        #else
        return false
        #endif
    }

    /// Between the header and the body's parts.
    private var contentSpacing: CGFloat {
        isCompact ? Theme.Spacing.xxs : Theme.Spacing.xs
    }

    private var topPadding: CGFloat {
        guard entry.startsGroup else { return Theme.Spacing.xxs }
        return isCompact ? Theme.Spacing.xs : Theme.Spacing.m
    }

    @ViewBuilder
    private func gutter(author: MessageAuthor) -> some View {
        if entry.startsGroup {
            // Up only into the row's own top padding; below the avatar the
            // gutter is empty.
            let slop = max(0, (Theme.Size.minHitTarget - avatarSize) / 2)
            MessageAvatar(author: author, size: avatarSize)
                .authorProfileButton(
                    name: author.name,
                    horizontalSlop: slop,
                    topSlop: min(slop, topPadding),
                    bottomSlop: slop
                ) {
                    openProfile(author)
                }
        } else if isHovering {
            Text(item.sentAt.formatted(date: .omitted, time: .shortened))
                .huddleText(Theme.Typography.timestamp.sized(WaddleTokens.FontSize.xxs))
                .monospacedDigit()
                .foregroundStyle(Theme.Colors.fgMuted)
                .lineLimit(1)
                .minimumScaleFactor(0.7)
                .padding(.top, Theme.Spacing.xxs)
        } else {
            Color.clear.frame(height: 1)
        }
    }

    /// The row's ground (web `wd-msg`): a mention of us in gold with a
    /// rail on the leading edge, then the scroll target, then hover.
    private var rowSurface: some View {
        let shape = RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous)
        let mentionsMe = inputs.mentionsMe
        return shape
            .fill(mentionsMe ? Theme.Colors.goldSubtle : Color.clear)
            .overlay(shape.fill(stateTint))
            .overlay(alignment: .leading) {
                if mentionsMe {
                    Theme.Colors.gold.frame(width: Theme.Size.rail)
                }
            }
            .clipShape(shape)
            .overlay {
                if isKeyboardFocused {
                    shape.strokeBorder(Theme.Colors.borderStrong, lineWidth: WaddleTokens.BorderWidth.hair)
                }
            }
    }

    private var stateTint: Color {
        if isKeyboardFocused || inputs.focus.isHighlighted { return Theme.State.selected }
        return isHovering ? Theme.State.hover : .clear
    }

    /// The row's thread from the feed; inside a thread, a reply's
    /// sub-thread.
    private func openThread() {
        actions.openThread(of: item, navigation: navigation, placement: placement)
    }

    private func openProfile(_ author: MessageAuthor) {
        let nick = item.conversation.isRoom ? item.from?.resource : nil
        navigation.showProfile(PeerProfileRoute(
            name: author.name,
            jid: author.avatarJID,
            room: nick == nil ? nil : item.conversation.jid,
            nick: nick
        ))
    }
}
