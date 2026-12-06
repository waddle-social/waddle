import SwiftUI
import WaddleKit

/// The content shown in both the timeline and the Inbox.
struct MessageReadOnlyContent: View {
    @Environment(SessionCoordinator.self) private var session
    let item: TimelineItem
    let presentation: MessageBodyPresentation?
    let media: MessageMedia
    let showsEditedMark: Bool
    var menu: MessageContextMenu?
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
                    openRoom: openRoom, menu: menu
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
            MessageLinkPreviewCard(preview: preview) { session.calls.state.isLive || session.calls.isLineBusy }
                .id(preview)
        }
    }
}

extension EnvironmentValues {
    @Entry var loadsOnlyVisibleMessageMedia = false
}

/// A lazy stack can prefetch rows, and a visible row can extend below its
/// viewport. Start each automatic media load when its own slot comes into view.
struct MessageMediaLoadGate<Content: View>: View {
    @Environment(\.loadsOnlyVisibleMessageMedia) private var waitsForVisibility
    @State private var canLoad = false
    private let content: (Bool) -> Content

    init(@ViewBuilder content: @escaping (Bool) -> Content) {
        self.content = content
    }

    var body: some View {
        if waitsForVisibility, !canLoad {
            content(false)
                .onGeometryChange(for: Bool.self) { geometry in
                    let space = NamedCoordinateSpace.scrollView(axis: .vertical)
                    return MessageMediaVisibility.allowsLoad(
                        frame: geometry.frame(in: space), viewportSize: geometry.bounds(of: space)?.size
                    )
                } action: { allowsLoad in
                    if allowsLoad { canLoad = true }
                }
        } else {
            content(true)
        }
    }
}
