import CryptoKit
import SwiftUI
import UniformTypeIdentifiers
import WaddleKit

/// A space's avatar and banner: pick an image to upload and publish as
/// the space's XEP-0503 item, or remove it.
struct AdminSpaceImagesSection: View {
    @Environment(SessionCoordinator.self) private var session
    let space: AdminSpace
    @State private var choosing: SpaceImageKind?
    @State private var working: SpaceImageKind?
    @State private var failure: String?

    var body: some View {
        Section {
            if let failure {
                ManagementErrorLabel(message: failure)
                    .listRowBackground(Theme.Colors.surface)
            }
            row("Avatar", kind: .avatar)
            row("Banner", kind: .banner)
        } header: {
            Text("Images")
        } footer: {
            FormSectionFooter("Shown on this server only. The avatar sits beside the space's name.")
        }
        .fileImporter(
            isPresented: Binding(get: { choosing != nil }, set: { if !$0 { choosing = nil } }),
            allowedContentTypes: [.image]
        ) { result in
            guard let kind = choosing else { return }
            choosing = nil
            guard case let .success(url) = result else { return }
            Task { await upload(url, as: kind) }
        }
    }

    private func row(_ title: String, kind: SpaceImageKind) -> some View {
        HStack {
            Text(title).huddleText(Theme.Typography.body)
            Spacer()
            if working == kind {
                ProgressView().controlSize(.small)
            } else {
                Button("Choose…") { choosing = kind }
                Button("Remove", role: .destructive) { Task { await remove(kind) } }
            }
        }
        .buttonStyle(.borderless)
        .listRowBackground(Theme.Colors.surface)
    }

    private func upload(_ url: URL, as kind: SpaceImageKind) async {
        failure = nil
        working = kind
        defer { working = nil }
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        guard let data = try? Data(contentsOf: url), !data.isEmpty else {
            failure = "Couldn't read that image."
            return
        }
        let mediaType = UTType(filenameExtension: url.pathExtension)?.preferredMIMEType ?? "image/png"
        guard mediaType.hasPrefix("image/") else {
            failure = "Choose an image file."
            return
        }
        let payload = AttachmentPayload(
            data: data, filename: "space-\(UUID().uuidString.lowercased()).\(url.pathExtension)",
            mediaType: mediaType, width: nil, height: nil)
        do {
            let shared = try await AttachmentUploader(session: session, protection: .plain)
                .upload(payload) { _ in }
            let sha1 = Insecure.SHA1.hash(data: data).map { String(format: "%02x", $0) }.joined()
            let image = SpaceImageUpload(url: shared.url, mediaType: mediaType, byteCount: data.count, sha1: sha1)
            try await session.setAdminSpaceImage(of: space, kind: kind, to: image)
        } catch {
            failure = "Couldn't publish the image. Only the space's owner can, and it must be under 25 MB."
        }
    }

    private func remove(_ kind: SpaceImageKind) async {
        failure = nil
        working = kind
        defer { working = nil }
        do {
            try await session.setAdminSpaceImage(of: space, kind: kind, to: nil)
        } catch {
            failure = "Couldn't remove the image."
        }
    }
}
