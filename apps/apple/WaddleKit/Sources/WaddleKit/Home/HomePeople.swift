import Foundation

public struct HomePeople {
    public let huddle: [Person]
    public let around: [Person]
    public let away: [Person]
    /// Online people before assigning huddle members to their own group or applying a search.
    public let onlineCount: Int
    /// Extension bots belong to rooms and refuse direct messages.
    public let bots: [RoomBot]

    @MainActor
    init(session: SessionCoordinator, participants: [GroupCallRosterRow]) {
        let people = PeopleList(session: session)
        let declared = session.directory.channels.flatMap { session.roomBots.bots(in: $0.roomJID) }
        let byJID = Dictionary(declared.map { ($0.jid, $0) }, uniquingKeysWith: { first, _ in first })
        bots = byJID.values.sorted {
            let order = $0.displayName.localizedStandardCompare($1.displayName)
            if order != .orderedSame { return order == .orderedAscending }
            return $0.jid.description < $1.jid.description
        }
        let known = people.here + people.away
        let knownByJID = Dictionary(uniqueKeysWithValues: known.map { ($0.jid, $0) })
        onlineCount = people.here.count { byJID[$0.jid] == nil }
        var inCall: [BareJID: Person] = [:]
        for participant in participants {
            guard let jid = participant.jid, jid != session.account.jid,
                  byJID[jid] == nil, inCall[jid] == nil else { continue }
            let person = knownByJID[jid]
            inCall[jid] = Person(
                jid: jid, name: person?.name ?? participant.name,
                availability: person?.availability ?? .available, status: person?.status, isInCall: true
            )
        }
        huddle = inCall.values.sorted {
            let order = $0.name.localizedStandardCompare($1.name)
            if order != .orderedSame { return order == .orderedAscending }
            return $0.jid.description < $1.jid.description
        }
        around = people.here.filter { inCall[$0.jid] == nil && byJID[$0.jid] == nil }
        away = people.away.filter { inCall[$0.jid] == nil && byJID[$0.jid] == nil }
    }

    public func matching(_ text: String) -> HomePeople {
        let query = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return self }
        func matches(_ person: Person) -> Bool {
            PeopleList.matches(name: person.name, jid: person.jid, query: query)
        }
        return HomePeople(
            huddle: huddle.filter(matches),
            around: around.filter(matches),
            away: away.filter(matches),
            bots: bots.filter { PeopleList.matches(name: $0.displayName, jid: $0.jid, query: query) },
            onlineCount: onlineCount
        )
    }

    private init(huddle: [Person], around: [Person], away: [Person], bots: [RoomBot], onlineCount: Int) {
        self.huddle = huddle
        self.around = around
        self.away = away
        self.bots = bots
        self.onlineCount = onlineCount
    }
}
