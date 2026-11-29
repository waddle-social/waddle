import Foundation

public struct HomeDirectMessage: Identifiable {
    public let person: Person
    public let lastActivity: Date
    public let preview: String?
    public let unread: Int

    public var id: BareJID { person.jid }
    public var conversation: ConversationID { .direct(id) }

    @MainActor
    static func recent(in session: SessionCoordinator, excluding calls: Set<ConversationID>) -> [HomeDirectMessage] {
        session.directory.directConversations.lazy.filter { !calls.contains($0.conversation) }.prefix(6).map { dm in
            let presence = session.presence.contacts[dm.peer]
            return HomeDirectMessage(
                person: Person(
                    jid: dm.peer, name: session.directory.title(for: dm.conversation),
                    availability: presence?.availability ?? .offline, status: presence?.status,
                    isInCall: session.presence.isInCall(dm.peer)
                ),
                lastActivity: dm.lastActivity, preview: dm.preview, unread: session.unread.count(for: dm.conversation)
            )
        }
    }
}
