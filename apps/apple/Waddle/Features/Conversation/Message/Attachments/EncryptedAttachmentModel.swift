import Foundation
import Observation
import SwiftUI
import WaddleKit

/// A decrypted XEP-0448 file held while its row needs the image.
struct DecryptedAttachment {
    let data: Data
    /// Set when the plaintext is a displayable image.
    let image: Image?
}

/// Fetches and decrypts one XEP-0448 file for its row. Images decrypt as
/// the row appears, within a small download cap, so the timeline shows
/// them; any other file downloads only when tapped and goes straight to
/// Quick Look, so a row never pulls a large file the user did not ask for.
@MainActor
@Observable
final class EncryptedAttachmentModel {
    enum Phase {
        /// A non-image file the user has not opened yet.
        case idle
        /// An automatic image load, deferred while the photo is far away.
        case loading
        /// An explicit download for Quick Look. Visibility cannot start a second request.
        case opening
        case decrypted(DecryptedAttachment)
        case failed
    }

    /// The largest ciphertext a row fetches without a tap.
    static let automaticDownloadLimit = 20 * 1024 * 1024

    let file: SharedFile
    let source: EncryptedFileSource
    private(set) var phase: Phase
    private(set) var openWhenLoaded = false
    /// The plaintext file Quick Look is showing.
    var previewURL: URL?

    init(file: SharedFile, source: EncryptedFileSource) {
        self.file = file
        self.source = source
        phase = EncryptedAttachmentModel.loadsAutomatically(file) ? .loading : .idle
    }

    /// Images decrypt as the row appears unless they declare a size over
    /// the automatic cap; those, like any other file, wait for a tap.
    private static func loadsAutomatically(_ file: SharedFile) -> Bool {
        file.isImage && (file.size ?? 0) <= automaticDownloadLimit
    }

    var hasFixedImageSize: Bool {
        Self.loadsAutomatically(file) && (file.width ?? 0) > 0 && (file.height ?? 0) > 0
    }

    func releaseImage() {
        guard hasFixedImageSize, case .decrypted(let photo) = phase, photo.image != nil else { return }
        phase = .loading
    }

    typealias Download = @Sendable (URL, Int) async throws -> Data
    private nonisolated static let remoteDownload: Download = { try await EncryptedFileDownloader.download(from: $0, limit: $1) }

    func loadImage(download: Download = EncryptedAttachmentModel.remoteDownload) async {
        guard case .loading = phase else { return }
        defer { if !Task.isCancelled { openWhenLoaded = false } }
        do {
            let data = try await Self.fetchAndDecrypt(
                file: file, source: source, limit: Self.automaticDownloadLimit, download: download
            )
            try Task.checkCancellation()
            phase = .decrypted(DecryptedAttachment(data: data, image: Image(data: data)))
            if openWhenLoaded { openPreview() }
        } catch EncryptedFileDownloadError.tooLarge {
            guard !Task.isCancelled else { return }
            // Bigger than it declared: offer it as a file to open instead.
            phase = .idle
            if openWhenLoaded { await openFile() }
        } catch {
            // A cancelled load (the row scrolled away) stays `.loading` so
            // the next appearance starts over.
            if !Task.isCancelled {
                phase = .failed
            }
        }
    }

    /// Opens the file from the row menu, including an image already loading for display.
    func requestOpen() async {
        switch phase {
        case .idle, .failed: await openFile()
        case .decrypted: openPreview()
        case .loading: openWhenLoaded = true
        case .opening: break
        }
    }

    /// Downloads, decrypts and previews a file that is not shown inline.
    /// Its plaintext lives only in the preview file.
    func openFile() async {
        switch phase {
        case .idle, .failed:
            break
        case .loading, .opening, .decrypted:
            return
        }
        phase = .opening
        defer { openWhenLoaded = false }
        do {
            let data = try await Self.fetchAndDecrypt(file: file, source: source, limit: EncryptedFileDecryptor.maximumCiphertextSize)
            previewURL = try DecryptedFileStore.write(data, for: file)
            phase = .idle
        } catch {
            phase = Task.isCancelled ? .idle : .failed
        }
    }

    func retry() async {
        guard case .failed = phase else { return }
        if Self.loadsAutomatically(file) {
            phase = .loading
            await loadImage()
        } else {
            await openFile()
        }
    }

    func openPreview() {
        guard case let .decrypted(attachment) = phase, previewURL == nil else { return }
        previewURL = try? DecryptedFileStore.write(attachment.data, for: file)
    }

    /// Download on the network, decrypt off the main actor.
    private nonisolated static func fetchAndDecrypt(
        file: SharedFile, source: EncryptedFileSource, limit: Int,
        download: Download = EncryptedAttachmentModel.remoteDownload
    ) async throws -> Data {
        guard let url = source.downloadURL else { throw EncryptedFileDownloadError.noHTTPSSource }
        let blob = try await download(url, limit)
        try Task.checkCancellation()
        return try await Task.detached(priority: .userInitiated) {
            try EncryptedFileDecryptor.decrypt(blob, source: source, file: file)
        }.value
    }
}
