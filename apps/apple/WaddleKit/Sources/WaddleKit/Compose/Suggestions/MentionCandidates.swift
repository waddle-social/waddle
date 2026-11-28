import Foundation

/// A mention suggestion and the target to record when it is picked. A
/// person is shown by display name and inserted as `@Display Name`; the
/// target is their bare JID, which is what the mention identifies.
public struct MentionCandidate: Hashable, Sendable {
    public let name: String
    public let target: MentionTarget
    /// The username shown beside the name, when it differs from it.
    public let detail: String?

    public init(name: String, target: MentionTarget, detail: String? = nil) {
        self.name = name
        self.target = target
        self.detail = detail.flatMap { $0.caseInsensitiveCompare(name) == .orderedSame ? nil : $0 }
    }

    public var token: String { "@" + name }

    public var jid: BareJID? {
        if case let .user(jid) = target { return jid }
        return nil
    }
}

public enum MentionCandidates {
    /// Broadcasts first (rooms only), then matching people with known
    /// addresses (the 1:1 peer, or occupants), then directory hits. The
    /// directory already matched its own hits. People are listed once per
    /// JID, shown by display name (`displayName` is the session's lookup)
    /// and found by display name, username or nick.
    public static func matching(
        _ query: String,
        occupants: [Occupant],
        ownNick: String,
        directoryUsers: [UserSearchResult] = [],
        ownJID: BareJID? = nil,
        peers: [BareJID] = [],
        broadcasts: Bool = true,
        displayName: (BareJID) -> String? = { _ in nil }
    ) -> [MentionCandidate] {
        let offered = broadcasts ? broadcastCandidates.filter { matches(query, $0.name) } : []
        let reserved = Set(broadcastCandidates.map { $0.name.lowercased() })
        var listed = Set(ownJID.map { [$0] } ?? [])
        var searchable: [BareJID: [String]] = [:]
        let known = peers.map { peer -> MentionCandidate in
            searchable[peer] = [peer.localpart ?? peer.domain]
            return person(peer, name: displayName(peer), username: peer.localpart)
        } + occupants.filter { $0.nick != ownNick }.compactMap { occupant -> MentionCandidate? in
            guard let jid = occupant.realJID else { return nil }
            searchable[jid, default: []] += [occupant.nick, jid.localpart ?? ""]
            return person(jid, name: occupant.displayName ?? displayName(jid) ?? occupant.nick, username: jid.localpart)
        }
        let people = known
            .sorted { ($0.name.lowercased(), $0.name) < ($1.name.lowercased(), $1.name) }
            .filter { candidate in
                guard let jid = candidate.jid, !reserved.contains(candidate.name.lowercased()) else { return false }
                return listed.insert(jid).inserted
            }
        let matchingPeople = people.filter { candidate in
            matches(query, candidate.name) || (candidate.jid.flatMap { searchable[$0] } ?? []).contains { matches(query, $0) }
        }
        let peopleByJID = Dictionary(people.compactMap { person in
            person.jid.map { ($0, person) }
        }, uniquingKeysWith: { first, _ in first })
        var shown = Set(matchingPeople.compactMap(\.jid))
        if let ownJID { shown.insert(ownJID) }
        let directoryMatches = directoryUsers.compactMap { user -> MentionCandidate? in
            let candidate = peopleByJID[user.jid]
                ?? person(user.jid, name: DisplayNames.clean(user.displayName) ?? displayName(user.jid), username: user.username)
            guard !reserved.contains(candidate.name.lowercased()), shown.insert(user.jid).inserted else { return nil }
            return candidate
        }
        return Array((offered + matchingPeople + directoryMatches).prefix(ComposerSuggestion.maximumRows))
    }

    private static let broadcastCandidates: [MentionCandidate] = [
        .init(name: "everyone", target: .everyone),
        .init(name: "here", target: .here),
    ]

    /// Shown by `name`, else by `username`, else by localpart.
    private static func person(_ jid: BareJID, name: String?, username: String?) -> MentionCandidate {
        let username = DisplayNames.clean(username)
        let shown = DisplayNames.clean(name) ?? username ?? DisplayNames.fallback(jid)
        return MentionCandidate(name: shown, target: .user(jid), detail: username)
    }

    private static func matches(_ query: String, _ value: String) -> Bool {
        query.isEmpty || value.range(of: query, options: [.caseInsensitive, .diacriticInsensitive]) != nil
    }
}
