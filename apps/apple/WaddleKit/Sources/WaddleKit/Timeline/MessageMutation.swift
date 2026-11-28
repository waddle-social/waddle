import Foundation

/// A stanza that changes an existing row instead of inserting one.
/// Extraction precedence follows destructiveness: moderation and
/// retraction are terminal, a correction replaces content, reactions and
/// safety scores only annotate.
public enum MessageMutation: Hashable, Sendable {
    /// XEP-0444: `emojis` is the sender's complete current set and replaces
    /// their previous one (empty clears). `senderName` is the display name
    /// stamped on the reaction, if any.
    case reaction(targetID: String, from: JID, senderKey: String, isMine: Bool, emojis: [String], senderName: String? = nil)
    /// XEP-0308: only the original author may correct. The correction
    /// replaces the text and the payloads tied to its offsets.
    case correction(targetID: String, from: JID, content: CorrectedContent)
    /// XEP-0424: only the original author may retract.
    case retraction(targetID: String, from: JID)
    /// XEP-0425: only the room itself may moderate.
    case moderation(targetID: String, from: JID, moderatedBy: String?, reason: String?)
    /// XEP-0422 `urn:waddle:safety-scores:1`: only the room itself may set
    /// scores for one room-verified original stanza and body revision.
    case safetyScores(targetID: String, from: JID, fastening: WireMessage.SafetyScoresFastening)
    /// XEP-0422 `urn:waddle:call-thread:0`: only the room itself may say
    /// the call it announced is over. The target is the anchor's origin id.
    case callEnded(targetID: String, from: JID, ended: CallThreadEnded)

    public var targetID: String {
        switch self {
        case let .reaction(targetID, _, _, _, _, _),
             let .correction(targetID, _, _),
             let .retraction(targetID, _),
             let .moderation(targetID, _, _, _),
             let .safetyScores(targetID, _, _),
             let .callEnded(targetID, _, _):
            return targetID
        }
    }

    public var from: JID {
        switch self {
        case let .reaction(_, from, _, _, _, _),
             let .correction(_, from, _),
             let .retraction(_, from),
             let .moderation(_, from, _, _),
             let .safetyScores(_, from, _),
             let .callEnded(_, from, _):
            return from
        }
    }

    /// Corrections and retractions may only touch the sender's own rows.
    var isSenderScoped: Bool {
        switch self {
        case .correction, .retraction: return true
        case .reaction, .moderation, .safetyScores, .callEnded: return false
        }
    }

    /// Extracts the mutation a stanza carries, if any.
    public static func of(_ message: WireMessage, isMine: Bool) -> MessageMutation? {
        guard let from = message.from else { return nil }
        let isGroupchat = message.isGroupchat
        // XEP-0425 is a MUC feature. A 1:1 peer claiming moderation is
        // ignored outright.
        if let moderation = message.moderation, isGroupchat {
            return .moderation(
                targetID: moderation.targetID,
                from: from,
                moderatedBy: moderation.moderatedBy,
                reason: moderation.reason
            )
        }
        // Scores are a room annotation. In 1:1 no sender is defined as
        // trusted to set them, so a peer's claim is ignored outright.
        if let fastening = message.safetyScores, isGroupchat {
            return .safetyScores(targetID: fastening.targetStanzaID, from: from, fastening: fastening)
        }
        // A room says when its own call ended. A call of two has no such
        // message, and a peer's claim of one is ignored outright. An
        // occupant's is not a mutation at all: their message stays a message.
        if let ended = message.callThreadEnded, isGroupchat, from.resource == nil {
            return .callEnded(targetID: ended.anchorID, from: from, ended: ended)
        }
        if let retractsID = message.retractsID {
            return .retraction(targetID: retractsID, from: from)
        }
        if let replacesID = message.replacesID, let body = message.body {
            return .correction(targetID: replacesID, from: from, content: CorrectedContent(wireBody: body, message: message))
        }
        if let reaction = message.reaction {
            return .reaction(
                targetID: reaction.targetID,
                from: from,
                senderKey: isGroupchat ? from.description : from.bare.description,
                isMine: isMine,
                emojis: reaction.emojis,
                senderName: message.senderDisplayName
            )
        }
        return nil
    }
}

/// XEP-0424/0308 author check: in a room the full occupant JID must match
/// (another occupant may not rewrite history); in 1:1 any resource of the
/// same account may.
func isSameAuthor(_ mutationFrom: JID, _ originalFrom: JID?, isGroupchat: Bool) -> Bool {
    guard let originalFrom else { return false }
    if isGroupchat {
        return mutationFrom == originalFrom
    }
    return mutationFrom.bare == originalFrom.bare
}

/// What a XEP-0308 correction replaces. Markup and references carry
/// offsets over the correction's own wire body, so they are replaced
/// together with the text; keeping the original's would style the wrong
/// characters. Attachments are kept unless the correction carries its own,
/// because clients that re-send only the text are common.
public struct CorrectedContent: Hashable, Sendable {
    /// Display body: the reply fallback already removed.
    public let body: String
    public let markupSpans: [MarkupSpan]
    public let references: [Reference]
    public let broadcastSpans: [BroadcastSpan]
    /// The correction's reply fallback range, which the offsets above
    /// include.
    public let replyFallback: Range<Int>?
    public let sharedFiles: [SharedFile]
    public let linkPreviews: [LinkPreview]
    /// Room-assigned stanza-id of this accepted body revision, if present.
    public let sourceRevisionID: String?
    private(set) var mediaCorrection: MediaCorrection?

    public init(body: String, markupSpans: [MarkupSpan], references: [Reference], broadcastSpans: [BroadcastSpan] = [], replyFallback: Range<Int>?, sharedFiles: [SharedFile], linkPreviews: [LinkPreview] = [], sourceRevisionID: String? = nil) {
        self.body = body
        self.markupSpans = markupSpans
        self.references = references
        self.broadcastSpans = broadcastSpans
        self.replyFallback = replyFallback
        self.sharedFiles = sharedFiles
        self.linkPreviews = linkPreviews
        self.sourceRevisionID = sourceRevisionID
    }

    /// From a received correction stanza.
    init(wireBody: String, message: WireMessage) {
        self.init(
            body: ReplyFallback.strip(wireBody, range: message.reply?.fallback),
            markupSpans: message.markupSpans,
            references: message.references,
            broadcastSpans: message.broadcastSpans,
            replyFallback: message.reply?.fallback,
            sharedFiles: message.sharedFiles,
            linkPreviews: message.linkPreviews,
            sourceRevisionID: message.from.flatMap { message.identity.stanzaID(assignedBy: $0.bare) }
        )
        if let targetID = message.replacesID {
            mediaCorrection = MediaCorrection(author: message.authorRealJID, originID: message.identity.originID, targetID: targetID)
        }
    }

    /// From a correction this client sends.
    init(body wireBody: String, options: OutboundOptions, linkPreviews: [LinkPreview] = []) {
        self.init(
            body: ReplyFallback.strip(wireBody, range: options.reply?.fallback),
            markupSpans: options.markupSpans,
            references: options.references,
            replyFallback: options.reply?.fallback,
            sharedFiles: options.sharedFiles,
            linkPreviews: linkPreviews
        )
    }
}

struct MediaCorrection: Hashable, Sendable {
    let author: BareJID?
    let originID: String?
    let targetID: String
}
