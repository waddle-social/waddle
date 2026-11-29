import Foundation
import Observation

/// One fetchable overview section: a room's feed or one of its threads, at
/// a given unread state. A preview is reused until the count, newest stanza
/// ID or read state changes.
struct UnreadOverviewSection: Hashable, Sendable {
    struct ID: Hashable {
        let room: BareJID
        let threadID: String?
    }

    let room: BareJID
    let threadID: String?
    let unread: Int
    let lastStanzaID: String?
    let readRevision: Int
    let readCursor: String?

    var id: ID { ID(room: room, threadID: threadID) }

    func hasSameReadState(as other: Self) -> Bool {
        readRevision == other.readRevision && readCursor == other.readCursor
    }
}

/// Observable state of the Activity overview.
@MainActor
@Observable
public final class UnreadOverviewStore {
    enum Request {
        case update(epoch: Int)
        case reload(epoch: Int)
        case followUp(epoch: Int)

        var epoch: Int {
            switch self {
            case let .update(epoch), let .reload(epoch), let .followUp(epoch): epoch
            }
        }

        var isReload: Bool {
            if case .reload = self { return true }
            return false
        }
    }

    struct Preview {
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

    @ObservationIgnored private var serial = 0
    @ObservationIgnored private var request: Request?
    @ObservationIgnored private var task: Task<Void, Never>?
    @ObservationIgnored private var visibleInboxes: Set<UUID> = []
    @ObservationIgnored private var needsReloadAfterDeparture = false
    @ObservationIgnored private var cache: [UnreadOverviewSection.ID: Preview] = [:]

    var reloadEpoch: Int? {
        isReloading ? request?.epoch : nil
    }

    var hasVisibleInbox: Bool { !visibleInboxes.isEmpty }

    var needsReload: Bool { !hasLoaded || didFail || needsReloadAfterDeparture }

    public func setInboxVisible(_ visible: Bool, id: UUID) {
        if visible {
            visibleInboxes.insert(id)
        } else if visibleInboxes.remove(id) != nil, !hasVisibleInbox, request != nil {
            needsReloadAfterDeparture = true
            cancelRequest()
        }
    }

    func isBusy(in epoch: Int) -> Bool { request?.epoch == epoch }

    /// Starts a refresh; results carrying an older serial are dropped.
    func begin(_ request: Request) -> Int {
        task?.cancel()
        serial += 1
        self.request = request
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

    func publish(_ groups: [UnreadOverviewGroup], refresh: Int) {
        guard isCurrent(refresh) else { return }
        self.groups = groups
    }

    public var galleryItems: [TimelineItem] {
        groups.flatMap { $0.messages + $0.threads.flatMap(\.messages) }
    }

    /// A completed batch can be shown while its newer snapshot is fetched.
    /// A read invalidates a preview even when the unread count recovered.
    func preview(for section: UnreadOverviewSection, completed: UnreadOverviewSection? = nil) -> Preview? {
        guard let preview = cache[section.id],
              preview.section.hasSameReadState(as: section),
              preview.section == section || preview.section == completed
        else { return nil }
        return preview
    }

    func remember(_ messages: [TimelineItem], for section: UnreadOverviewSection, refresh: Int) {
        guard isCurrent(refresh) else { return }
        cache[section.id] = Preview(section: section, messages: messages)
    }

    /// Records a successful refresh and forgets sections no longer shown.
    func finish(refresh: Int, keeping sections: [UnreadOverviewSection]) {
        guard isCurrent(refresh) else { return }
        let current = Dictionary(uniqueKeysWithValues: sections.map { ($0.id, $0) })
        cache = cache.filter { id, preview in
            current[id]?.hasSameReadState(as: preview.section) == true
        }
        hasLoaded = true
        if isReloading {
            didFail = false
            needsReloadAfterDeparture = false
        }
    }

    func fail(refresh: Int) {
        guard isCurrent(refresh) else { return }
        hasLoaded = true
        didFail = true
    }

    func end(refresh: Int) {
        guard isCurrent(refresh) else { return }
        request = nil
        task = nil
        isLoading = false
        isReloading = false
    }

    private func cancelRequest() {
        task?.cancel()
        serial += 1
        end(refresh: serial)
    }

    /// Sign-out or a fresh session: drop answers still in flight and all previews.
    func reset() {
        cancelRequest()
        groups = []
        cache = [:]
        hasLoaded = false
        didFail = false
        needsReloadAfterDeparture = false
    }
}
