import SwiftUI
import WaddleKit

/// The content shown in both the timeline and the Inbox.
struct MessageReadOnlyContent: View {
    @Environment(SessionCoordinator.self) private var session
    let item: TimelineItem
    let presentation: MessageBodyPresentation?
    let media: MessageMedia
    let showsEditedMark: Bool
    let isSelectable: Bool
    let openImage: (MediaGallery.Source) -> Void
    let openRoom: (BareJID) -> Void
    @Binding var attachmentToOpen: MessageMedia.Attachment.ID?
    let openStickerPack: (StickerPackLocation) -> Void

    var body: some View {
        if let tombstone = item.tombstone {
            MessageTombstoneView(tombstone: tombstone)
        } else {
            content
        }
    }

    @ViewBuilder
    private var content: some View {
        switch media.inlineBody {
        case .withheld:
            EmptyView()
        case let .image(url):
            MessageImageAttachment(file: MessageContent.inlineImageFile(url)) { openImage(.inline(url)) }
        case .text:
            if let presentation {
                MessageRichBody(
                    presentation: presentation, showsEditedMark: showsEditedMark,
                    isSelectable: isSelectable, openRoom: openRoom
                )
            }
        }
        if let withheld = media.withheld {
            WithheldMediaCard(media: withheld) { session.loadRemoteMedia(for: item) }
        }
        if !media.visibleAttachments.isEmpty {
            MessageAttachmentsView(
                attachments: media.attachments,
                isSticker: item.message.isSticker,
                openImage: openImage,
                attachmentToOpen: $attachmentToOpen,
                openStickerPack: media.stickerPackLocation.map { pack in
                    { openStickerPack(pack) }
                }
            )
        }
        ForEach(Array(media.linkPreviews.enumerated()), id: \.offset) { _, preview in
            MessageLinkPreviewCard(preview: preview) { session.calls.state.isLive }
                .id(preview)
        }
    }
}
