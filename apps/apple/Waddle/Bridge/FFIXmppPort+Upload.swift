import Foundation
import WaddleKit

/// XEP-0363 upload.
extension FFIXmppPort {
    func requestUploadSlot(filename: String, size: Int, mediaType: String) async -> UploadSlot? {
        guard let bytes = UInt64(exactly: size), let service = await uploadServiceJID() else { return nil }
        let slot = await client.requestUploadSlot(
            serviceJid: service.description,
            filename: filename,
            size: bytes,
            contentType: mediaType
        )
        return slot.flatMap(FFIInbound.uploadSlot)
    }

    func setSpaceImage(of space: AdminSpace, kind: SpaceImageKind, image: SpaceImageUpload?) async throws {
        let wireKind: WaddleSpaceImageKind = kind == .avatar ? .avatar : .banner
        try await mappingPortErrors { () async throws -> Void in
            if let image {
                try await client.publishSpaceImage(
                    service: space.service.description, node: space.node, kind: wireKind,
                    image: WaddleSpaceImage(
                        url: image.url.absoluteString, contentType: image.mediaType,
                        bytes: UInt32(clamping: image.byteCount), id: image.sha1))
            } else {
                try await client.retractSpaceImage(service: space.service.description, node: space.node, kind: wireKind)
            }
        }
    }

    /// Discovered once per port; a failed discovery is retried next time.
    private func uploadServiceJID() async -> BareJID? {
        if let known = uploadService.withLock({ $0 }) {
            return known
        }
        guard let discovered = FFIInbound.bareJID(await client.discoverUploadService()) else { return nil }
        uploadService.withLock { $0 = discovered }
        return discovered
    }
}
