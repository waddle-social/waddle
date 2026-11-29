import Foundation
import Observation

/// One fetchable overview section: a room's feed or one of its threads, at
/// a given unread state. A fetched section is reused until its count or
/// newest stanza id changes, so a refresh refetches only what moved.
struct UnreadOverviewSection: Hashable, Sendable {
    struct ID: Hashable {
        let room: BareJID
        let threadID: String?
    }

    let room: BareJID
    let threadID: String?
    let unread: Int
    let lastStanzaID: String?

    var id: ID { ID(room: room, threadID: threadID) }
}

/// Observable state of the Activity overview.
@MainActor
@Observable
public final class UnreadOverviewStore {
    enum Request {
        case update
        case reload(epoch: Int)
    }

    private struct CachedPreview {
        let section: UnreadOverviewSection
        let messages: [TimelineItem]
    }

    public private(set) var groups: [UnreadOverviewGroup] = []
    public private(set) var isLoading = false
    /// At least one refresh finished since the session started.
    public private(set) var hasLoaded = false
    /// The latest inbox reload failed before it could update the overview.
    public private(set) var didFail = false

    @ObservationIgnored private var serial = 0
    @ObservationIgnored private var request: Request?
    @ObservationIgnored private var cache: [UnreadOverviewSection.ID: CachedPreview] = [:]

    var reloadEpoch: Int? {
        if case let .reload(epoch) = request { return epoch }
        return nil
    }

    /// Starts a refresh; results carrying an older serial are dropped.
    func begin(_ request: Request = .update) -> Int {
        serial += 1
        self.request = request
        isLoading = true
        return serial
    }

    func isCurrent(_ refresh: Int) -> Bool {
        refresh == serial
    }

    func publish(_ groups: [UnreadOverviewGroup], refresh: Int) {
        guard isCurrent(refresh) else { return }
        self.groups = groups
    }

    func cached(_ section: UnreadOverviewSection) -> [TimelineItem]? {
        guard let preview = cache[section.id], preview.section == section else { return nil }
        return preview.messages
    }

    func lastPreview(for section: UnreadOverviewSection) -> [TimelineItem] {
        cache[section.id]?.messages ?? []
    }

    func remember(_ messages: [TimelineItem], for section: UnreadOverviewSection, refresh: Int) {
        guard isCurrent(refresh) else { return }
        cache[section.id] = CachedPreview(section: section, messages: messages)
    }

    /// Records a successful refresh and forgets sections no longer shown.
    func finish(refresh: Int, keeping sections: [UnreadOverviewSection]) {
        guard isCurrent(refresh) else { return }
        let ids = Set(sections.map(\.id))
        cache = cache.filter { ids.contains($0.key) }
        hasLoaded = true
        if reloadEpoch != nil { didFail = false }
    }

    func fail(refresh: Int) {
        guard isCurrent(refresh) else { return }
        hasLoaded = true
        didFail = true
    }

    func end(refresh: Int) {
        guard isCurrent(refresh) else { return }
        request = nil
        isLoading = false
    }

    /// Sign-out or a fresh session: drop everything, including answers
    /// still in flight.
    func reset() {
        serial += 1
        request = nil
        groups = []
        cache = [:]
        isLoading = false
        hasLoaded = false
        didFail = false
    }
}
