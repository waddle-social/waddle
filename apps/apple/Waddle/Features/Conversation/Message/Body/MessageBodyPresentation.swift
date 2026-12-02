import WaddleKit

/// One layout supplies both the row's rich text and its room actions.
struct MessageBodyPresentation {
    let blocks: [RichBlock]
    let roomLinks: MessageRoomLinks

    /// `mentionNames`: display names of the people the body mentions.
    init?(
        item: TimelineItem, account: AccountIdentity, channels: [Channel], actor: String,
        mentionNames: [BareJID: String] = [:]
    ) {
        guard item.tombstone == nil, MessageContent.visibleBody(of: item) != nil,
              MessageMedia.inlineImageURL(of: item) == nil else { return nil }
        let rendered = RichTextLayout.blocks(
            for: item, account: account, mentionNames: mentionNames, detectLinks: MessageLinkDetector.links(in:)
        )
        blocks = MeAction.hiddenScalarCount(ofBody: item.body) > 0
            ? MeActionLine.blocks(rendered, actor: actor)
            : rendered
        roomLinks = MessageRoomLinks(blocks: blocks, channels: channels)
    }
}

extension MessageBodyPresentation {
    /// What a body's layout depends on besides the message.
    struct Context: Equatable {
        let account: AccountIdentity
        let channels: [Channel]
        /// The author's name, for a `/me` line.
        let actor: String
        /// Display names of the people the body mentions.
        let mentionNames: [BareJID: String]

        @MainActor
        static func resolve(_ item: TimelineItem, authorName: String, in session: SessionCoordinator) -> Context {
            var mentionNames: [BareJID: String] = [:]
            for jid in RichTextLayout.mentionedAccounts(in: item) {
                mentionNames[jid] = session.names.displayName(of: jid)
            }
            return Context(
                account: session.account, channels: session.directory.channels, actor: authorName, mentionNames: mentionNames
            )
        }
    }
}

/// Laying a body out (blocks, detected links, room links) is the costly part of a row. A row's
/// own view is evaluated again for a hover or for a highlight, and must not lay the body out
/// again then: the layout is kept until one of its inputs changes.
final class MessageBodyPresentationMemo {
    private var inputs: (item: TimelineItem, context: MessageBodyPresentation.Context)?
    private var presentation: MessageBodyPresentation?

    func presentation(for item: TimelineItem, in context: MessageBodyPresentation.Context) -> MessageBodyPresentation? {
        if inputs?.item != item || inputs?.context != context {
            inputs = (item, context)
            presentation = MessageBodyPresentation(
                item: item, account: context.account, channels: context.channels, actor: context.actor,
                mentionNames: context.mentionNames
            )
        }
        return presentation
    }
}

extension MessageRoomLinks {
    @MainActor
    static func open(_ room: BareJID, using navigation: NavigationModel, channels: [Channel]) {
        guard let room = RoomLinks.availableRoom(room, in: channels) else { return }
        navigation.open(.room(room))
    }
}
