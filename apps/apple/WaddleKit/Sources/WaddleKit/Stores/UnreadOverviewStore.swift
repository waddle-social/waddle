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
        case update(epoch: Int)
        case reload(epoch: Int)

        var epoch: Int {
            switch self {
            case let .update(epoch), let .reload(epoch): epoch
            }
        }

        var isReload: Bool {
            if case .reload = self { return true }
            return false
        }
    }

    private struct CachedPreview {
        let section: UnreadOverviewSection
        let messages: [TimelineItem]
    }

    public private(set) var groups: [UnreadOverviewGroup] = []
    public private(set) var isLoading = false
    public private(set) var isReloading = false
    /// At least one refresh finished since the session started.
    public private(set) var hasLoaded = false
    /// The latest inbox reload failed before it could update the overview.
    public private(set) var didFail = false
    private var awaitingPreviews: Set<UnreadOverviewSection.ID> = []

    @ObservationIgnored private var serial = 0
    @ObservationIgnored private var request: Request?
    @ObservationIgnored private var task: Task<Void, Never>?
    @ObservationIgnored private var updateQueued = false
    @ObservationIgnored private var cache: [UnreadOverviewSection.ID: CachedPreview] = [:]

    var reloadEpoch: Int? {
        isReloading ? request?.epoch : nil
    }

    func queueUpdate(ifBusyIn epoch: Int) -> Bool {
        guard request?.epoch == epoch else { return false }
        updateQueued = true
        return true
    }

    /// Starts a refresh; results carrying an older serial are dropped.
    func begin(_ request: Request = .update(epoch: 0)) -> Int {
        task?.cancel()
        serial += 1
        self.request = request
        updateQueued = false
        isLoading = true
        isReloading = request.isReload
        return serial
    }

    func track(_ task: Task<Void, Never>) {
        self.task = task
    }

    func isCurrent(_ refresh: Int) -> Bool {
        refresh == serial
    }

    func publish(_ groups: [UnreadOverviewGroup], awaiting sections: [UnreadOverviewSection] = [], refresh: Int) {
        guard isCurrent(refresh) else { return }
        self.groups = groups
        awaitingPreviews = Set(sections.map(\.id))
    }

    /// An open gallery can keep its image while an updated preview is pending.
    /// The Inbox rows themselves always use the current section's preview.
    public var galleryItems: [TimelineItem] {
        groups.flatMap { group in
            let feed = galleryItems(in: .init(room: group.room, threadID: nil), current: group.messages)
            return feed + group.threads.flatMap {
                galleryItems(in: .init(room: group.room, threadID: $0.key.threadID), current: $0.messages)
            }
        }
    }

    private func galleryItems(in section: UnreadOverviewSection.ID, current: [TimelineItem]) -> [TimelineItem] {
        awaitingPreviews.contains(section) ? cache[section]?.messages ?? current : current
    }

    func cached(_ section: UnreadOverviewSection) -> [TimelineItem]? {
        guard let preview = cache[section.id], preview.section == section else { return nil }
        return preview.messages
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
        if isReloading { didFail = false }
    }

    func fail(refresh: Int) {
        guard isCurrent(refresh) else { return }
        hasLoaded = true
        didFail = true
    }

    @discardableResult
    func end(refresh: Int, continuing: Bool = true) -> Bool {
        guard isCurrent(refresh) else { return false }
        let queued = continuing && updateQueued
        if !queued { awaitingPreviews = [] }
        request = nil
        task = nil
        updateQueued = false
        isLoading = false
        isReloading = false
        return queued
    }

    /// Sign-out or a fresh session: drop everything, including answers
    /// still in flight.
    func reset() {
        task?.cancel()
        serial += 1
        end(refresh: serial)
        groups = []
        cache = [:]
        hasLoaded = false
        didFail = false
    }
}
