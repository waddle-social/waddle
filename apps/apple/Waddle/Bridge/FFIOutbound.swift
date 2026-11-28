import Foundation
import WaddleKit

/// Pure WaddleKit → FFI conversions. Offsets that do not fit the FFI's
/// `u32` are dropped rather than wrapped.
enum FFIOutbound {
    static func statusPreference(_ mode: PresenceMode) -> WaddleStatusPreference {
        switch mode {
        case .automatic: .automatic
        case .manual(.available): .manual(status: .available)
        case .manual(.chat): .manual(status: .chat)
        case .manual(.away): .manual(status: .away)
        case .manual(.doNotDisturb): .manual(status: .dnd)
        }
    }

    /// An empty field is left off the wire.
    static func tune(_ tune: UserTune) -> WaddleTune {
        WaddleTune(
            artist: tune.artist.nilIfEmpty, title: tune.title.nilIfEmpty, source: tune.album.nilIfEmpty,
            track: nil, uri: tune.link.nilIfEmpty, lengthSeconds: nil, rating: nil
        )
    }

    /// The card never carries `fn` or `photo`: the sign-in provider owns
    /// the name and picture, and the server keeps its own when they are
    /// left out (it refuses a card that changes them).
    static func vcard(_ details: ProfileDetails) -> WaddleVCard4 {
        WaddleVCard4(
            fullName: nil, nickname: details.nickname.nilIfEmpty,
            pronouns: details.pronouns.nilIfEmpty, note: details.bio.nilIfEmpty,
            url: details.link.nilIfEmpty, photoUri: nil
        )
    }

    /// `stanzaID` is stamped as the stanza `@id` and XEP-0359
    /// `<origin-id/>`; for a send it must be the client id the local
    /// echo is keyed by.
    static func sendOptions(_ options: OutboundOptions, stanzaID: String?) -> WaddleSendOptions {
        WaddleSendOptions(
            stanzaId: stanzaID,
            subject: nil,
            reply: options.reply.map(replyTarget),
            fallback: options.reply?.fallback.flatMap(fallbackRange),
            thread: options.thread.map { WaddleThreadTarget(id: $0.id, parent: $0.parent) },
            markupSpans: options.markupSpans.compactMap(markupSpan),
            references: options.references.compactMap(reference),
            sharedFiles: options.sharedFiles.map(sharedFile),
            linkPreviewToken: options.linkPreviewToken?.rawValue,
            requestDisplayedMarker: options.requestDisplayedMarker,
            chatStateActive: options.chatStateActive,
            mucPm: false,
            sticker: options.sticker.map { WaddleStickerRef(packId: $0.packID, packJid: nil, packNode: nil) },
            mentionDirectory: options.mentionDirectory.map(mentionDirectory)
        )
    }

    static func mentionDirectory(_ directory: MentionDirectory) -> WaddleMentionDirectory {
        WaddleMentionDirectory(
            targets: directory.targets.map {
                WaddleMentionTarget(label: $0.label, jid: $0.jid.description, displayName: $0.displayName)
            },
            broadcasts: directory.broadcasts
        )
    }

    static func replyTarget(_ reply: OutboundOptions.Reply) -> WaddleReplyTarget {
        WaddleReplyTarget(authorJid: reply.author.description, messageId: reply.targetID)
    }

    static func fallbackRange(_ range: Range<Int>) -> WaddleFallbackRange? {
        guard let start = UInt32(exactly: range.lowerBound), let end = UInt32(exactly: range.upperBound) else { return nil }
        return WaddleFallbackRange(start: start, end: end)
    }

    static func markupSpan(_ span: MarkupSpan) -> WaddleMarkupSpan? {
        guard let start = UInt32(exactly: span.start), let end = UInt32(exactly: span.end) else { return nil }
        let (type, uri) = markupType(span.kind)
        return WaddleMarkupSpan(spanType: type, start: start, end: end, uri: uri)
    }

    static func markupType(_ kind: MarkupSpan.Kind) -> (WaddleMarkupSpanType, String?) {
        switch kind {
        case .bold: return (.bold, nil)
        case .italic: return (.italic, nil)
        case .strikethrough: return (.strikethrough, nil)
        case .code: return (.code, nil)
        case .codeBlock: return (.codeBlock, nil)
        case .blockquote: return (.blockquote, nil)
        case let .link(url): return (.link, url.absoluteString)
        }
    }

    static func reference(_ reference: Reference) -> WaddleReference? {
        guard let begin = UInt32(exactly: reference.begin), let end = UInt32(exactly: reference.end) else { return nil }
        return WaddleReference(refType: referenceType(reference.kind), uri: reference.uri, begin: begin, end: end, anchor: nil)
    }

    static func referenceType(_ kind: Reference.Kind) -> WaddleReferenceType {
        switch kind {
        case .mention: return .mention
        case .data: return .data
        case let .other(value): return .other(value: value)
        }
    }

    static func sharedFile(_ file: SharedFile) -> WaddleSharedFile {
        WaddleSharedFile(
            url: file.url.absoluteString,
            name: file.name,
            mediaType: file.mediaType,
            size: file.size.flatMap { UInt64(exactly: $0) },
            width: file.width.flatMap { UInt32(exactly: $0) },
            height: file.height.flatMap { UInt32(exactly: $0) },
            desc: file.description,
            hashes: fileHashes(file.digests),
            disposition: file.disposition == .inline ? "inline" : disposition(forMediaType: file.mediaType),
            encrypted: file.encrypted.map(encryptedFile)
        )
    }

    /// XEP-0300 digests of the file itself. XEP-0448 requires one for an
    /// encrypted file. The core sends SHA-256 only and refuses a message
    /// that names another algorithm, so others are left out.
    static func fileHashes(_ digests: FileDigests) -> [WaddleStickerHash] {
        digests.xep0300
            .filter { $0.algorithm == HashAlgorithm.sha256.rawValue }
            .map { WaddleStickerHash(algo: $0.algorithm, valueB64: $0.base64) }
    }

    /// XEP-0446 disposition inferred from the media type: media a client
    /// renders in place is `inline`, everything else an `attachment`.
    static func disposition(forMediaType mediaType: String?) -> String {
        guard let mediaType else { return "attachment" }
        let rendersInline = mediaType.hasPrefix("image/")
            || mediaType.hasPrefix("video/")
            || mediaType.hasPrefix("audio/")
            || mediaType == "application/pdf"
        return rendersInline ? "inline" : "attachment"
    }

    static func encryptedFile(_ source: EncryptedFileSource) -> WaddleEncryptedFile {
        WaddleEncryptedFile(
            cipher: source.cipher.rawValue,
            keyB64: source.keyBase64,
            ivB64: source.ivBase64,
            hashes: source.digests.xep0300.map { WaddleEncryptedFileHash(algo: $0.algorithm, valueB64: $0.base64) },
            sources: source.sources.map(\.absoluteString)
        )
    }
}

private extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}
