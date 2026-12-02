import WaddleKit

/// Everything a message row is drawn from besides its own hover. There is
/// a row for every loaded message, and the stores behind these values are
/// account-wide, so the row itself reads none of them: it is given this
/// value and drawn again only when the value differs (#3084).
///
/// Whatever a row shows that can change has to be in here, or the row
/// goes stale. Parts of a row that observe for themselves (reactions,
/// delivery, the hover toolbar, the menus) are not.
struct MessageRowInputs: Equatable {
    let entry: TimelineFeedEntry
    let showsThreadChip: Bool
    let author: MessageAuthor
    let mediaDecision: RemoteMediaDecision
    /// What the row's actions depend on: its thread, pin and pin access.
    let actionContext: MessageActionContext
    let mentionsMe: Bool
    let focus: MessageRowFocus
    let isCompact: Bool
    let bodyContext: MessageBodyPresentation.Context

    var item: TimelineItem { entry.item }

    /// Reads the stores. Run inside a view's body, it makes that view
    /// follow them; keep it cheap, since it runs for every loaded row
    /// whenever one of them changes.
    @MainActor
    static func resolve(
        _ entry: TimelineFeedEntry, showsThreadChip: Bool, focus: MessageRowFocus, session: SessionCoordinator,
        actions: MessageActionModel, isCompact: Bool
    ) -> MessageRowInputs {
        let item = entry.item
        let authorJID = session.authorJID(of: item)
        let occupant: Occupant? = if item.conversation.isRoom, let nick = item.from?.resource {
            session.presence.occupant(named: nick, in: item.conversation.jid)
        } else {
            nil
        }
        let author = MessageAuthor.resolve(
            item,
            occupant: occupant,
            authorJID: authorJID,
            isBot: authorJID.map { session.roomBots.isDeclared($0, in: item.conversation.jid) } ?? false,
            name: session.names.authorName(of: item),
            remote: session.names.remoteMarker(of: authorJID)
        )
        return MessageRowInputs(
            entry: entry,
            showsThreadChip: showsThreadChip,
            author: author,
            mediaDecision: session.remoteMediaDecision(for: item),
            actionContext: actions.context(for: entry, session: session),
            mentionsMe: session.mentionsMe(item),
            focus: focus,
            isCompact: isCompact,
            bodyContext: .resolve(item, authorName: author.name, in: session)
        )
    }
}

/// Whether a row has the keyboard focus or the highlight. Both move from
/// row to row, a key press at a time, so they are read apart from the
/// stores: a move then costs each loaded row two comparisons.
struct MessageRowFocus: Equatable {
    let isKeyboardFocused: Bool
    /// Briefly, after the timeline scrolled to the row.
    let isHighlighted: Bool

    @MainActor
    init(of entry: TimelineFeedEntry, in actions: MessageActionModel) {
        isKeyboardFocused = actions.keyboardFocusedMessageID == entry.id
        isHighlighted = actions.highlightedID == entry.id
    }
}
