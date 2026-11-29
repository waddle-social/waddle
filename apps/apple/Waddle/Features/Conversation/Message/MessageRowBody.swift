import SwiftUI
import WaddleKit

/// The timeline adds reply and delivery controls around the shared content.
struct MessageRowBody: View {
    @Environment(MessageActionModel.self) private var actions
    @Environment(SessionCoordinator.self) private var session
    let entry: TimelineFeedEntry
    let presentation: MessageBodyPresentation?
    let showsThreadChip: Bool
    let media: MessageMedia
    let openThread: () -> Void
    let openImage: (MediaGallery.Source) -> Void
    let openRoom: (BareJID) -> Void
    @Binding var attachmentToOpen: MessageMedia.Attachment.ID?

    private var item: TimelineItem { entry.item }

    var body: some View {
        if !actions.isThread, let target = item.message.reply {
            MessageReplyPreview(target: target, parent: entry.replyParent, isRoom: item.conversation.isRoom, names: session.names) {
                if let parent = entry.replyParent {
                    actions.showMessage(parent.presentationID)
                }
            }
        }
        MessageReadOnlyContent(
            item: item, presentation: presentation, media: media, showsEditedMark: item.isEdited && !entry.startsGroup,
            isSelectable: isSelectable, openImage: openImage, openRoom: openRoom, attachmentToOpen: $attachmentToOpen,
            openStickerPack: actions.showStickerPack
        )
        if item.tombstone == nil {
            if !item.reactions.isEmpty {
                MessageReactionsBar(item: item)
            }
            if showsThreadChip, !actions.isThread, let thread = entry.thread, thread.replyCount > 0 {
                MessageThreadCard(summary: thread, action: openThread)
            }
        }
        if actions.isThread, let thread = entry.thread, thread.replyCount > 0 {
            MessageSubThreadLink(count: thread.replyCount, action: openThread)
        }
        if item.isMine {
            MessageDeliveryView(item: item)
        }
    }

    /// On Mac selectable text would take the right-click from the row's menu.
    private var isSelectable: Bool {
        #if os(iOS)
        true
        #else
        actions.selectableRow == item.presentationID
        #endif
    }
}
