import SwiftUI
import WaddleKit

/// A decrypted XEP-0448 image, sized like a plain inline image; tap
/// previews it. A decrypted GIF plays.
struct DecryptedImageAttachment: View {
    let file: SharedFile
    let image: Image
    /// The plaintext when it is a GIF.
    let animatedData: Data?
    let isSticker: Bool
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            sized
                .clipShape(RoundedRectangle(cornerRadius: isSticker ? 0 : Theme.Radius.medium, style: .continuous))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(file.description ?? file.displayName))
        .accessibilityAddTraits(.isImage)
        .accessibilityHint(Text("Opens a preview"))
    }

    @ViewBuilder
    private var sized: some View {
        if isSticker {
            picture(fill: false).frame(width: 120, height: 120)
        } else {
            SizedMessageImage(file: file, picture: picture)
        }
    }

    @ViewBuilder
    private func picture(fill: Bool) -> some View {
        if let animatedData {
            AnimatedImageView(data: animatedData)
        } else if fill {
            image.resizable().scaledToFill()
        } else {
            image.resizable().scaledToFit()
        }
    }
}

/// A decrypted XEP-0448 file that is not an image; tap previews it.
struct DecryptedFileCard: View {
    let file: SharedFile
    let kind: MessageAttachmentKind
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            MessageFileCardLabel(
                symbol: kind.symbolName,
                title: file.displayName,
                detail: kind.detail(size: file.size),
                trailingSymbol: "lock.open"
            )
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text("\(kind.noun), \(file.displayName), encrypted"))
        .accessibilityHint(Text("Opens a preview"))
    }
}
