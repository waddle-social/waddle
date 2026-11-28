import Foundation
import WaddleKit

/// Copy that depends on the conversation's name and kind.
struct ConversationHeaderText: Hashable {
    let name: String
    /// A space channel (shown with `#`), not a group DM or a 1:1.
    let isChannel: Bool

    var title: String { isChannel ? "#\(name)" : name }

    var composerPlaceholder: String { "Message \(title)" }

    var beginningTitle: String { "Beginning of \(title)" }

    var emptyTitle: String { isChannel ? "This is the start of \(title)" : "Say hi to \(name)" }

    var emptyMessage: String {
        isChannel ? "Messages sent here are visible to everyone in the room." : "Messages you send appear here."
    }

    var searchPrompt: String { "Search \(title)" }

    struct Subtitle {
        let text: String
        var expiresAt: Date?
    }

    @MainActor
    static func make(for conversation: ConversationID, session: SessionCoordinator) -> ConversationHeaderText {
        let isGroupDM = session.directory.channel(for: conversation.jid)?.isGroupDM == true
        return ConversationHeaderText(
            name: session.directory.title(for: conversation),
            isChannel: conversation.isRoom && !isGroupDM
        )
    }

    @MainActor
    static func subtitle(
        for conversation: ConversationID, session: SessionCoordinator, now: Date = Date()
    ) -> Subtitle? {
        if conversation.isRoom {
            return roomSubtitle(
                occupantCount: session.presence.occupants[conversation.jid]?.values.filter { !$0.isBot }.count,
                summary: session.directory.channel(for: conversation.jid)?.summary
            ).map { Subtitle(text: $0) }
        }
        let peer = conversation.jid
        let presence = session.presence.contacts[peer]
        let status = PeerStatusText(
            availability: presence?.availability ?? .offline,
            status: presence?.status,
            isInCall: session.presence.isInCall(peer)
        )
        let call = DirectCallStatus(peer: peer, state: session.calls.state, elsewhere: session.calls.elsewhere.calls, now: now)
        return Subtitle(text: status.directLine(callWithPeer: call), expiresAt: call?.expiresAt)
    }

    /// Member count while joined, else the channel summary.
    static func roomSubtitle(occupantCount: Int?, summary: String?) -> String? {
        if let occupantCount, occupantCount > 0 {
            return occupantCount == 1 ? "1 member" : "\(occupantCount) members"
        }
        let trimmed = summary?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? nil : trimmed
    }
}
