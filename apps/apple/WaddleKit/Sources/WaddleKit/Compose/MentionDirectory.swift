import Foundation

/// Who a typed `@label` can address in a conversation. The Rust send
/// builder turns each typed token that names a target (by label or display
/// name) into an XEP-0372 mention reference to its bare JID, so a name
/// typed without the `@` popover still addresses its person. Ranges the composer already references (popover
/// picks) are left alone.
public struct MentionDirectory: Hashable, Sendable, Codable {
    public struct Target: Hashable, Sendable, Codable {
        /// The label typed after `@` (a room nick or username). Matched
        /// case-insensitively.
        public let label: String
        public let jid: BareJID
        /// The display name, which may also be typed after `@`
        /// (`@Alice Liddell`). The core fills one it learned when nil.
        public let displayName: String?

        public init(label: String, jid: BareJID, displayName: String? = nil) {
            self.label = label
            self.jid = jid
            self.displayName = DisplayNames.clean(displayName)
        }
    }

    public var targets: [Target]
    /// Resolve `@everyone` / `@here` to broadcast mention URIs.
    public var broadcasts: Bool

    public init(targets: [Target], broadcasts: Bool) {
        self.targets = targets
        self.broadcasts = broadcasts
    }

    /// The people the `@` popover offers in a room: occupants whose real
    /// JID is known, other than us, then the XEP-0055 directory users the
    /// room's mention searches found (people with no MUC presence, labelled
    /// by username), plus the room broadcasts. Each carries its display
    /// name (the stamped one, else `displayName`'s). An occupant's nick
    /// always wins: a directory user whose username collides with a label
    /// already listed is left out, as is our own account.
    public static func room(
        occupants: some Sequence<Occupant>,
        ownNick: String?,
        directoryUsers: [UserSearchResult] = [],
        ownJID: BareJID? = nil,
        displayName: (BareJID) -> String? = { _ in nil }
    ) -> MentionDirectory {
        let present = occupants
            .filter { $0.nick != ownNick }
            .compactMap { occupant in
                occupant.realJID.map {
                    Target(label: occupant.nick, jid: $0, displayName: occupant.displayName ?? displayName($0))
                }
            }
            .sorted { $0.label.lowercased() < $1.label.lowercased() }
        var labels = Set(present.map { $0.label.lowercased() })
        let absent = people(directoryUsers, labels: &labels, ownJID: ownJID, displayName: displayName)
        return MentionDirectory(targets: present + absent, broadcasts: true)
    }

    /// Who a typed `@label` can address in a 1:1: the peer, by username
    /// and display name, then the directory users this conversation's `@`
    /// searches found. No broadcasts: there is no room to address.
    public static func direct(
        peer: BareJID,
        directoryUsers: [UserSearchResult] = [],
        ownJID: BareJID? = nil,
        displayName: (BareJID) -> String? = { _ in nil }
    ) -> MentionDirectory {
        let label = DisplayNames.fallback(peer)
        var labels: Set<String> = [label.lowercased()]
        let peerTarget = Target(label: label, jid: peer, displayName: displayName(peer))
        let absent = people(directoryUsers.filter { $0.jid != peer }, labels: &labels, ownJID: ownJID, displayName: displayName)
        return MentionDirectory(targets: [peerTarget] + absent, broadcasts: false)
    }

    private static func people(
        _ users: [UserSearchResult], labels: inout Set<String>, ownJID: BareJID?, displayName: (BareJID) -> String?
    ) -> [Target] {
        var targets: [Target] = []
        for user in users.sorted(by: { $0.username.lowercased() < $1.username.lowercased() }) {
            guard user.jid != ownJID, labels.insert(user.username.lowercased()).inserted else { continue }
            targets.append(Target(label: user.username, jid: user.jid, displayName: user.displayName ?? displayName(user.jid)))
        }
        return targets
    }
}
