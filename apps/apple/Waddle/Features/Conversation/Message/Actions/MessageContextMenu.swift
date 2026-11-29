import SwiftUI
import WaddleKit

/// The message actions shared by the row menu and the Mac text menu.
struct MessageContextMenu: View {
    let item: TimelineItem
    let media: MessageMedia
    let available: [MessageAction]
    let session: SessionCoordinator
    let actions: MessageActionModel
    let perform: (MessageAction) -> Void
    let openURL: OpenURLAction
    let openEncryptedAttachment: (MessageMedia.Attachment.ID) -> Void

    private struct Item {
        let title: String
        let symbol: String
        var isDestructive = false
        let perform: () -> Void
    }

    private enum Entry {
        case reactions([MessageAction])
        case item(Item)
        case divider
        case timestamp(String)
    }

    private var entries: [Entry] {
        let timestamp = Entry.timestamp(item.sentAt.formatted(date: .abbreviated, time: .shortened))
        guard item.tombstone == nil else { return [timestamp] }
        let reactions = available.filter { if case .react = $0 { true } else { false } }
        var entries: [Entry] = reactions.isEmpty ? [] : [.reactions(reactions)]
        entries += items([.addReaction, .reply, .startThread, .openThread])
        if let text = MessageContent.visibleBody(of: item) {
            entries.append(.item(Item(title: "Copy text", symbol: "doc.on.doc") { MessagePasteboard.copy(text) }))
        }
        for attachment in media.attachments {
            entries.append(.item(Item(title: attachmentTitle(attachment, in: media), symbol: "") {
                openAttachment(attachment, openURL: openURL, openEncryptedAttachment: openEncryptedAttachment)
            }))
        }
        if let pack = media.stickerPackLocation {
            entries.append(.item(Item(title: "View sticker pack", symbol: "face.smiling") {
                actions.showStickerPack(pack)
            }))
        }
        entries += items([.pin, .unpin])
        if let row = MessageSafetyScoresButton.markerRow(for: item.safetyScores) {
            entries.append(.item(Item(
                title: MessageSafetyScoresButton.title + "…", symbol: MessageSafetyScoreStyle.symbol(for: row.category)
            ) { actions.showSafetyScores(for: item) }))
        }
        if available.contains(where: \.isOwn) {
            entries.append(.divider)
            entries += items([.edit, .delete])
        }
        if !item.isMine, item.actionTargetID != nil, session.canModerate(in: item.conversation) {
            entries.append(.divider)
            entries.append(.item(Item(title: "Remove message", symbol: "shield.lefthalf.filled", isDestructive: true) {
                actions.requestRemoval(of: item)
            }))
        }
        entries.append(timestamp)
        return entries
    }

    private func items(_ wanted: [MessageAction]) -> [Entry] {
        available.filter(wanted.contains).map { action in
            .item(Item(title: action.title, symbol: action.symbol, isDestructive: action == .delete) { perform(action) })
        }
    }

    var body: some View {
        ForEach(Array(entries.enumerated()), id: \.offset) { _, entry in
            switch entry {
            case let .reactions(reactions):
                ControlGroup {
                    ForEach(reactions, id: \.self) { action in
                        Button {
                            perform(action)
                        } label: {
                            if case let .react(emoji) = action { Text(emoji) }
                        }
                        .accessibilityLabel(Text(action.accessibilityLabel))
                    }
                }
                .controlGroupStyle(.palette)
            case let .item(item):
                Button(role: item.isDestructive ? .destructive : nil, action: item.perform) {
                    if item.symbol.isEmpty {
                        Text(item.title)
                    } else {
                        Label(item.title, systemImage: item.symbol)
                    }
                }
            case .divider:
                Divider()
            case let .timestamp(text):
                Text(text)
            }
        }
    }

    #if os(macOS)
    func appendItems(to menu: NSMenu) {
        if !menu.items.isEmpty { menu.addItem(.separator()) }
        for entry in entries {
            switch entry {
            case let .reactions(reactions):
                let item = NSMenuItem(title: "Quick reactions", action: nil, keyEquivalent: "")
                let submenu = NSMenu(title: item.title)
                for action in reactions {
                    submenu.addItem(MessageNativeMenuItem(title: action.title) { perform(action) })
                }
                item.submenu = submenu
                menu.addItem(item)
            case let .item(item):
                menu.addItem(MessageNativeMenuItem(title: item.title, symbol: item.symbol, perform: item.perform))
            case .divider:
                menu.addItem(.separator())
            case let .timestamp(text):
                let timestamp = NSMenuItem(title: text, action: nil, keyEquivalent: "")
                timestamp.isEnabled = false
                menu.addItem(timestamp)
            }
        }
    }
    #endif
}

extension MessageAction {
    /// The SF Symbol the toolbar and the menu show.
    var symbol: String {
        switch self {
        case .react: "face.smiling"
        case .addReaction: "face.smiling"
        case .reply: "arrowshape.turn.up.left"
        case .startThread, .openThread: "bubble.left.and.bubble.right"
        case .pin: "pin"
        case .unpin: "pin.slash"
        case .edit: "pencil"
        case .delete: "trash"
        }
    }
}

/// VoiceOver custom actions mirroring the context menu and the row's
/// buttons, since the row is one combined element. With
/// `opensThreadOnActivate` (a post with replies on touch), activating the
/// row opens its thread, as a tap does.
struct MessageAccessibilityActions: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.openURL) private var openURL
    let item: TimelineItem
    let media: MessageMedia
    /// The row's actions. VoiceOver gets every one but the quick reactions.
    let available: [MessageAction]
    let perform: (MessageAction) -> Void
    let opensThreadOnActivate: Bool
    let authorName: String
    let openThread: () -> Void
    /// A row with a thread of its own to open: a post with replies in the
    /// feed, or a reply in a thread view whose sub-thread has messages.
    let hasSubThreadLink: Bool
    let openProfile: () -> Void
    let openImage: (MediaGallery.Source) -> Void
    let openEncryptedAttachment: (MessageMedia.Attachment.ID) -> Void
    let roomActions: [MessageRoomLinks.Action]
    let openRoom: (BareJID) -> Void

    @ViewBuilder
    func body(content: Content) -> some View {
        if opensThreadOnActivate {
            customActions(content)
                .accessibilityAction(.default) { openThread() }
        } else {
            customActions(content)
        }
    }

    private var spoken: [MessageAction] {
        available.filter { action in
            switch action {
            case .react: false
            default: true
            }
        }
    }

    private func customActions(_ content: Content) -> some View {
        content.accessibilityActions {
            ForEach(spoken, id: \.self) { action in
                Button(action.accessibilityLabel) { perform(action) }
            }
            // A deleted message has no actions but keeps its thread, on
            // every platform and in the feed as well as inside a thread.
            if item.tombstone != nil, hasSubThreadLink {
                Button("Open thread", action: openThread)
            }
            Button("\(authorName), open profile", action: openProfile)
            if let row = MessageSafetyScoresButton.markerRow(for: item.safetyScores) {
                Button("Show \(row.title.lowercased()) content signal") { actions.showSafetyScores(for: item) }
            }
            if let pack = media.stickerPackLocation {
                Button("View sticker pack") { actions.showStickerPack(pack) }
            }
            ForEach(MediaGallery.images(in: item, media: media)) { image in
                Button("Open image \(image.accessibilityName)") { openImage(image.id.source) }
            }
            attachmentOpenActions(media: media, openURL: openURL, openEncryptedAttachment: openEncryptedAttachment)
            if let preview = media.linkPreviews.first {
                Button("Open link") { openURL(preview.url) }
            }
            ForEach(roomActions) { action in
                Button("Open room \(action.name)") { openRoom(action.room) }
            }
            if session.deliveries.state(of: item.id) == .failed {
                Button("Retry sending") { Task { await session.retry(clientID: item.id) } }
                Button("Discard") { session.discard(clientID: item.id, in: item.conversation) }
            }
        }
    }
}

/// Makes every visible attachment available from the row's menus.
@MainActor
private func attachmentOpenActions(
    media: MessageMedia, openURL: OpenURLAction, openEncryptedAttachment: @escaping (MessageMedia.Attachment.ID) -> Void
) -> some View {
    ForEach(media.attachments) { attachment in
        Button(attachmentTitle(attachment, in: media)) {
            openAttachment(attachment, openURL: openURL, openEncryptedAttachment: openEncryptedAttachment)
        }
    }
}

private func attachmentTitle(_ attachment: MessageMedia.Attachment, in media: MessageMedia) -> String {
    if media.attachments.count > 1, !attachment.file.displayName.isEmpty {
        return "Open attachment \(attachment.file.displayName)"
    }
    return "Open attachment"
}

@MainActor
private func openAttachment(
    _ attachment: MessageMedia.Attachment, openURL: OpenURLAction, openEncryptedAttachment: (MessageMedia.Attachment.ID) -> Void
) {
    if case .encrypted = attachment.presentation {
        openEncryptedAttachment(attachment.id)
    } else {
        openURL(attachment.file.url)
    }
}

/// Copies message text to the system pasteboard.
enum MessagePasteboard {
    @MainActor
    static func copy(_ text: String) {
        #if os(iOS)
        UIPasteboard.general.string = text
        #elseif os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        #endif
    }
}
