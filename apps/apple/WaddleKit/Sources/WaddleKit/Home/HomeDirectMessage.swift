import Foundation

public struct HomeDirectMessage: Identifiable {
    public let person: Person
    public let lastActivity: Date
    public let preview: String?
    public let unread: Int
    public let disambiguatingAddress: String?

    public var id: BareJID { person.jid }
    public var conversation: ConversationID { .direct(id) }
    public var accessibilityName: String {
        person.name == id.description ? person.name : "\(person.name) (\(id))"
    }

    @MainActor
    static func recent(in session: SessionCoordinator, excluding calls: Set<ConversationID>) -> (rows: [Self], unread: Int) {
        let eligible = session.directory.directConversations.filter { !calls.contains($0.conversation) }
        let unread = eligible.reduce(0) { $0 + session.unread.count(for: $1.conversation) }
        let visible = eligible.prefix(6).map { (dm: $0, name: session.directory.title(for: $0.conversation)) }
        let byName = Dictionary(grouping: visible) { $0.name.lowercased() }
        let rows = visible.map { dm, name in
            let presence = session.presence.contacts[dm.peer]
            return HomeDirectMessage(
                person: Person(
                    jid: dm.peer, name: name,
                    availability: presence?.availability ?? .offline, status: presence?.status,
                    isInCall: session.presence.isInCall(dm.peer)
                ),
                lastActivity: dm.lastActivity, preview: dm.preview, unread: session.unread.count(for: dm.conversation),
                disambiguatingAddress: (byName[name.lowercased(), default: []].count > 1 && name != dm.peer.description)
                    ? dm.peer.description : nil
            )
        }
        return (rows, unread)
    }
}
