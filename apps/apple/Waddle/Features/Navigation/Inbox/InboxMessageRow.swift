import SwiftUI
import WaddleKit

/// The header opens the conversation while the content has its own controls.
struct InboxMessageRow: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @State private var bodyLayout = MessageBodyPresentationMemo()
    @State private var stickerPack: StickerPackLocation?
    let item: TimelineItem
    var isThreadReply = false
    let onOpen: () -> Void
    let openImage: (MediaGallery.Image.ID) -> Void

    var body: some View {
        let author = MessageAuthor.resolve(
            item, occupant: nil, authorJID: session.authorJID(of: item), name: session.names.authorName(of: item),
            remote: session.names.remoteMarker(of: session.authorJID(of: item))
        )
        let presentation = bodyLayout.presentation(for: item, in: .resolve(item, authorName: author.name, in: session))
        let media = MessageMedia(item: item, decision: session.remoteMediaDecision(for: item))
        HStack(alignment: .top, spacing: Theme.Spacing.m) {
            MessageAvatar(author: author, size: Theme.Size.rowAvatar)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                header(author: author.name, remote: author.remote)
                MessageReadOnlyContent(
                    item: item, presentation: presentation, media: media, showsEditedMark: item.isEdited,
                    openImage: { openImage(.init(row: item.presentationID, source: $0)) },
                    openRoom: { MessageRoomLinks.open($0, using: navigation, channels: session.directory.channels) },
                    attachmentToOpen: .constant(nil), openStickerPack: { stickerPack = $0 }
                )
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.leading, isThreadReply ? Theme.Spacing.xl + Theme.Spacing.l : Theme.Spacing.l)
        .padding(.trailing, Theme.Spacing.l)
        .padding(.vertical, Theme.Spacing.m)
        .sheet(item: $stickerPack) { location in
            StickerPackSheet(location: location)
                .carryingCallDock()
                .environment(session)
        }
    }

    private func header(author: String, remote: RemoteMarker?) -> some View {
        let time = ListTimestamp.string(for: item.sentAt)
        return Button(action: onOpen) {
            HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.s) {
                Text(author)
                    .huddleText(Theme.Typography.author)
                    .foregroundStyle(Theme.Colors.fg)
                    .lineLimit(1)
                if let remote {
                    RemoteMarkerView(marker: remote, isInteractive: false)
                }
                Text(time)
                    .huddleText(Theme.Typography.timestamp)
                    .foregroundStyle(Theme.Colors.fgSoft)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .huddleTouchTarget()
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text("\(author), \(time)"))
        .accessibilityHint(Text(isThreadReply ? "Opens the thread" : "Opens the room"))
    }
}
