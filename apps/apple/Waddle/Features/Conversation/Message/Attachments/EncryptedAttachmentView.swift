import QuickLook
import SwiftUI
import WaddleKit

/// A XEP-0448 file, shown like a plain attachment from its plaintext
/// `<file/>` metadata once decrypted.
struct EncryptedAttachmentView: View {
    @Environment(\.messageMediaLoading) private var loading
    @State private var model: EncryptedAttachmentModel
    @Binding private var openRequested: Bool
    let kind: MessageAttachmentKind
    let isSticker: Bool

    init(file: SharedFile, source: EncryptedFileSource, kind: MessageAttachmentKind, isSticker: Bool,
         openRequested: Binding<Bool>) {
        _model = State(initialValue: EncryptedAttachmentModel(file: file, source: source))
        _openRequested = openRequested
        self.kind = kind
        self.isSticker = isSticker
    }

    var body: some View {
        let fixedSize = loading == .liveTimeline && !isSticker && model.hasFixedImageSize
        MessageMediaLoadGate(fixedSize: fixedSize) { canLoad in
            let needsImage = canLoad || model.openWhenLoaded
            content(fixedSize: fixedSize, needsImage: needsImage).task(id: needsImage) {
                if needsImage {
                    await model.loadImage()
                } else if fixedSize, case .decrypted = model.phase {
                    // A brief excursion beyond the warm region should not
                    // force another download on the way back.
                    do { try await Task.sleep(for: .milliseconds(300)) } catch { return }
                    model.releaseImage()
                }
            }
        }
            .onChange(of: openRequested, initial: true) { _, requested in
                guard requested else { return }
                openRequested = false
                Task { await model.requestOpen() }
            }
            .quickLookPreview($model.previewURL)
            .onChange(of: model.previewURL) { closedURL, currentURL in
                if currentURL == nil, let closedURL {
                    DecryptedFileStore.remove(closedURL)
                }
            }
    }

    @ViewBuilder
    private func content(fixedSize: Bool, needsImage: Bool) -> some View {
        switch model.phase {
        case .idle:
            EncryptedAttachmentIdleCard(file: model.file, kind: kind) {
                Task { await model.openFile() }
            }
        case .loading, .opening:
            if fixedSize {
                SizedMessageImage(file: model.file) { _ in
                    Color.clear.overlay {
                        if needsImage {
                            ProgressView().accessibilityLabel(Text("Decrypting \(model.file.displayName)"))
                        }
                    }
                }
            } else {
                EncryptedAttachmentLoadingCard(file: model.file, kind: kind)
            }
        case .failed:
            EncryptedAttachmentFailedCard(file: model.file) {
                Task { await model.retry() }
            }
        case let .decrypted(attachment):
            if let image = attachment.image {
                DecryptedImageAttachment(
                    file: model.file,
                    image: image,
                    animatedData: GifMedia.isGIF(data: attachment.data) ? attachment.data : nil,
                    isSticker: isSticker
                ) {
                    model.openPreview()
                }
            } else {
                DecryptedFileCard(file: model.file, kind: kind) {
                    model.openPreview()
                }
            }
        }
    }
}
