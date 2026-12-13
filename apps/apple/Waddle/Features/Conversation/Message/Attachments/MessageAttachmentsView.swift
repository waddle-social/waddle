import SwiftUI
import WaddleKit

/// XEP-0447 files and XEP-0448 encrypted files from the row's media projection.
struct MessageAttachmentsView: View {
    let attachments: [MessageMedia.Attachment]
    let isSticker: Bool
    let openImage: (MediaGallery.Source) -> Void
    @Binding var attachmentToOpen: MessageMedia.Attachment.ID?
    /// Opens the pack a sticker is from; nil when it names none.
    var openStickerPack: (() -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: WaddleTokens.Spacing.s1Half) {
            ForEach(attachments) { attachment in
                content(attachment)
            }
        }
    }

    @ViewBuilder
    private func content(_ attachment: MessageMedia.Attachment) -> some View {
        let file = attachment.file
        switch attachment.presentation {
        case let .encrypted(source):
            EncryptedAttachmentView(
                file: file, source: source, kind: MessageAttachmentKind(file), isSticker: isSticker,
                openRequested: Binding(
                    get: { attachmentToOpen == attachment.id },
                    set: { if !$0, attachmentToOpen == attachment.id { attachmentToOpen = nil } }
                )
            )
        case .image where isSticker:
            MessageStickerView(file: file, openPack: openStickerPack)
        case .image:
            MessageImageAttachment(file: file) { openImage(.attachment(attachment.id)) }
        case .audio:
            InlineMediaPlayer(file: file, medium: .audio)
        case .video:
            InlineMediaPlayer(file: file, medium: .video)
        case .pdf:
            PDFAttachmentView(file: file)
        case .file:
            MessageFileCard(file: file, kind: MessageAttachmentKind(file))
        }
    }
}

/// An inline image capped to the media width; tap opens the gallery.
/// GIFs play and other images display as stills.
struct MessageImageAttachment: View {
    let file: SharedFile
    let open: () -> Void
    @Environment(\.messageMediaLoading) private var loading

    private var isGIF: Bool {
        GifMedia.isGIF(mediaType: file.mediaType, url: file.url)
    }

    private var remembersGIFSize: Bool {
        #if os(macOS)
        loading == .liveTimeline && isGIF
        #else
        false
        #endif
    }

    var body: some View {
        Button(action: open) {
            SizedMessageImage(file: file, picture: picture)
                .clipShape(RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(file.description ?? file.displayName))
        .accessibilityAddTraits(.isImage)
        .accessibilityHint(Text("Opens the image gallery"))
    }

    @ViewBuilder
    private func picture(fill: Bool) -> some View {
        if !fill, remembersGIFSize {
            TimelineGIFFrame { onSize in
                gatedPicture(fill: true, onSize: onSize)
            }
            .id(file.url)
        } else {
            gatedPicture(fill: fill)
                .id(file.url)
        }
    }

    private func gatedPicture(fill: Bool, onSize: ((CGSize) -> Void)? = nil) -> some View {
        MessageMediaLoadGate(fixedSize: fill) { canLoad in
            if !canLoad && fill {
                Color.clear
            } else if !canLoad {
                placeholder(symbol: nil, usesDeclaredSize: fill)
            } else {
                RemoteImageDataView(url: file.url) { phase in
                    phaseView(phase, fill: fill, onSize: onSize)
                }
            }
        }
    }

    @ViewBuilder
    private func phaseView(_ phase: RemoteImageDataPhase, fill: Bool, onSize: ((CGSize) -> Void)?) -> some View {
        switch phase {
        case let .success(data):
            if isGIF {
                AnimatedImageView(data: data, onSize: onSize)
            } else if let image = Image(data: data) {
                image.resizable().aspectRatio(contentMode: fill ? .fill : .fit)
            } else {
                placeholder(symbol: "photo.badge.exclamationmark", usesDeclaredSize: fill)
            }
        case .failure:
            placeholder(symbol: "photo.badge.exclamationmark", usesDeclaredSize: fill)
        case .empty:
            placeholder(symbol: nil, usesDeclaredSize: fill)
        }
    }

    private func placeholder(symbol: String?, usesDeclaredSize: Bool) -> some View {
        ZStack {
            Theme.Colors.surface2
            if let symbol {
                Image(systemName: symbol)
                    .font(.title2)
                    .foregroundStyle(Theme.Colors.fgMuted)
            } else {
                ProgressView()
            }
        }
        .frame(minWidth: usesDeclaredSize ? nil : 160, minHeight: usesDeclaredSize ? nil : 120)
    }
}

private let maxMessageImageHeight: CGFloat = 320

/// A GIF shared as a link has no declared dimensions. Keep just its
/// aspect-fit size when the player scrolls away. Updating the frame in
/// place lets the first decode continue playing without a second load.
private struct TimelineGIFFrame<Picture: View>: View {
    let picture: (@escaping (CGSize) -> Void) -> Picture
    @State private var ideal = CGSize(width: 160, height: 120)

    var body: some View {
        MessageImageFrame(ideal: ideal) {
            Color.clear.overlay {
                picture { size in
                    ideal = AnimatedImageLayout.fittedSize(
                        size, in: ProposedViewSize(width: Theme.Size.mediaMaxWidth, height: maxMessageImageHeight)
                    )
                }
            }
        }
    }
}

/// Sizes both downloaded and decrypted photos within the proposed column.
struct SizedMessageImage<Picture: View>: View {
    let file: SharedFile
    let picture: (_ fill: Bool) -> Picture

    var body: some View {
        if let size = MessageContent.mediaSize(
            width: file.width,
            height: file.height,
            maxWidth: Double(Theme.Size.mediaMaxWidth),
            maxHeight: Double(maxMessageImageHeight)
        ) {
            MessageImageFrame(ideal: CGSize(width: size.width, height: size.height)) {
                Color.clear.overlay { picture(true) }
            }
        } else {
            picture(false)
                .frame(maxWidth: Theme.Size.mediaMaxWidth, maxHeight: maxMessageImageHeight, alignment: .leading)
        }
    }
}

/// Fits a declared image size to the column's width, keeping its aspect ratio.
private struct MessageImageFrame: Layout {
    let ideal: CGSize

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let width = min(proposal.width ?? ideal.width, ideal.width)
        return CGSize(width: width, height: ideal.height * width / ideal.width)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews[0].place(at: bounds.origin, anchor: .topLeading, proposal: ProposedViewSize(bounds.size))
    }
}

/// A sticker: the image alone, without chrome. GIF stickers play. The
/// row hides a sticker's text, so a picture that cannot be fetched is
/// replaced by that text.
struct MessageStickerView: View {
    let file: SharedFile
    /// Opens the pack the sticker is from; nil when it names none.
    var openPack: (() -> Void)?

    var body: some View {
        tappable
            .accessibilityLabel(Text(file.description ?? "Sticker"))
            .accessibilityAddTraits(.isImage)
    }

    @ViewBuilder
    private var tappable: some View {
        if let openPack {
            Button(action: openPack) { sticker }
                .buttonStyle(.plain)
                .accessibilityHint(Text("Shows the pack this sticker is from"))
        } else {
            sticker
        }
    }

    private var sticker: some View {
        MessageMediaLoadGate { canLoad in
            if canLoad {
                stickerImage
            } else {
                Color.clear.frame(width: 120, height: 120)
            }
        }
        .id(file.url)
    }

    @ViewBuilder
    private var stickerImage: some View {
        if GifMedia.isGIF(mediaType: file.mediaType, url: file.url) {
            RemoteImageDataView(url: file.url) { phase in
                switch phase {
                case let .success(data):
                    AnimatedImageView(data: data, maxPixelSize: 360).frame(width: 120, height: 120)
                case .empty:
                    Color.clear.frame(width: 120, height: 120)
                case .failure:
                    unavailable
                }
            }
        } else {
            AsyncImage(url: file.url) { phase in
                switch phase {
                case let .success(image):
                    image.resizable().scaledToFit().frame(width: 120, height: 120)
                case .empty:
                    Color.clear.frame(width: 120, height: 120)
                case .failure:
                    unavailable
                @unknown default:
                    unavailable
                }
            }
        }
    }

    /// What the sticker shows, in words, where its picture would be.
    private var unavailable: some View {
        Label(file.description ?? "Sticker", systemImage: "face.smiling")
            .huddleText(Theme.Typography.body)
            .foregroundStyle(Theme.Colors.fgMuted)
    }
}

/// A file offered as an explicit download.
struct MessageFileCard: View {
    @Environment(\.openURL) private var openURL
    let file: SharedFile
    let kind: MessageAttachmentKind

    var body: some View {
        Button {
            openURL(file.url)
        } label: {
            MessageFileCardLabel(
                symbol: kind.symbolName,
                title: file.displayName,
                detail: kind.detail(size: file.size),
                trailingSymbol: "arrow.down.circle"
            )
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text("\(kind.noun), \(file.displayName)"))
    }
}

/// Shared card layout for file attachments.
struct MessageFileCardLabel: View {
    let symbol: String
    let title: String
    let detail: String
    let trailingSymbol: String

    var body: some View {
        HStack(spacing: Theme.Spacing.m) {
            Image(systemName: symbol)
                .huddleText(Theme.Typography.subtitle)
                .foregroundStyle(Theme.Colors.actionText)
                .frame(width: WaddleTokens.ControlHeight.md, height: WaddleTokens.ControlHeight.md)
                .background(
                    RoundedRectangle(cornerRadius: Theme.Radius.small, style: .continuous)
                        .fill(Theme.Colors.actionSubtle)
                )
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(title)
                    .huddleText(Theme.Typography.label.weight(700))
                    .foregroundStyle(Theme.Colors.fg)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(detail)
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .lineLimit(1)
            }
            Spacer(minLength: Theme.Spacing.s)
            Image(systemName: trailingSymbol)
                .foregroundStyle(Theme.Colors.fgMuted)
                .accessibilityHidden(true)
        }
        .padding(Theme.Spacing.m)
        .frame(maxWidth: Theme.Size.mediaMaxWidth, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous)
                .fill(Theme.Colors.surface)
        )
        .overlay(
            RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous)
                .strokeBorder(Theme.Colors.border, lineWidth: WaddleTokens.BorderWidth.hair)
        )
        .contentShape(Rectangle())
    }
}
