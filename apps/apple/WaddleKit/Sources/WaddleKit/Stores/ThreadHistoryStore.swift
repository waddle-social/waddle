import Foundation
import Observation

/// One room thread as fetched with the Waddle MAM thread filter: its root
/// (the filter includes it) and its replies, oldest first. The filter
/// matches the thread id only, so a page holds no sub-thread messages;
/// should one arrive, it stays out of `replies`.
public struct ThreadHistory: Equatable, Sendable {
    struct RemovedReplies: Equatable, Sendable {
        var room: BareJID?
        var archiveUIDs: Set<String> = []
        var stanzaIDs: Set<String> = []

        func contains(_ item: TimelineItem) -> Bool {
            guard let room, item.conversation == .room(room) else { return false }
            return item.roomArchiveUID.map(archiveUIDs.contains) == true || item.roomStanzaID.map(stanzaIDs.contains) == true
        }
    }

    public var root: TimelineItem?
    public var replies: [TimelineItem]
    var removedReplies = RemovedReplies()

    public init(root: TimelineItem?, replies: [TimelineItem]) {
        self.root = root
        self.replies = replies
    }

    /// Reduces a thread page through a scratch timeline, so corrections,
    /// retractions and reactions inside the page apply to their targets.
    @MainActor
    public static func build(from page: ArchivePage, thread: ThreadKey, account: AccountIdentity) -> ThreadHistory {
        let scratch = TimelineStore()
        scratch.account = account
        scratch.ingest(contentsOf: page.messages)
        return read(from: scratch.timeline(for: .room(thread.room)), thread: thread)
    }

    @MainActor
    static func read(from timeline: ConversationTimeline, thread: ThreadKey) -> ThreadHistory {
        let root = timeline.item(withID: thread.threadID)
            ?? timeline.items.first { $0.isFeedVisible && $0.message.thread == thread.threadID }
        return ThreadHistory(root: root, replies: timeline.threadReplies(threadID: thread.threadID))
    }

    /// Merge the room's local rows after applying removals confirmed by
    /// this thread's latest archive page.
    public func merging(live: [TimelineItem]) -> [TimelineItem] {
        Self.merged(live: live.filter { !removedReplies.contains($0) }, fetched: replies)
    }

    /// Live replies from the conversation timeline plus fetched ones it
    /// does not have, oldest first. A live row wins over its fetched copy,
    /// matched by room stanza ID, by the room archive's ID, or by an
    /// unambiguous verified author alias. Matching rows keep their place
    /// in the archive's order among replies with the same timestamp.
    public static func merged(live: [TimelineItem], fetched: [TimelineItem]) -> [TimelineItem] {
        guard !fetched.isEmpty else { return live }
        typealias Positioned = (item: TimelineItem, archiveIndex: Int)
        var sharedRows: [Int: Positioned] = [:]
        let archiveOrder = fetched.enumerated().compactMap { index, archived -> Positioned? in
            guard let liveIndex = liveMatch(for: archived, at: index, in: live, fetched: fetched) else {
                return (archived, index)
            }
            guard sharedRows[liveIndex] == nil else { return nil }
            var item = live[liveIndex]
            if item.timestamp == nil { item.message.timestamp = archived.timestamp }
            let positioned = (item, index)
            sharedRows[liveIndex] = positioned
            return positioned
        }
        // For equal timestamps, place room-only rows relative to a shared
        // neighbor. Without a shared row at that time, put room rows first.
        let sharedTimes = Set(sharedRows.values.map { $0.item.sentAt })
        var nextShared: [Date: Int] = [:]
        let reversedRoomOrder = live.indices.reversed().compactMap { index -> Positioned? in
            if let shared = sharedRows[index] {
                nextShared[shared.item.sentAt] = shared.archiveIndex
                return nil
            }
            let item = live[index]
            let fallback = sharedTimes.contains(item.sentAt) ? fetched.endIndex : -1
            return (item, nextShared[item.sentAt] ?? fallback)
        }
        return (Array(reversedRoomOrder.reversed()) + archiveOrder).enumerated()
            .sorted { lhs, rhs in
                let left = lhs.element
                let right = rhs.element
                if left.item.sentAt != right.item.sentAt { return left.item.sentAt < right.item.sentAt }
                if left.archiveIndex != right.archiveIndex { return left.archiveIndex < right.archiveIndex }
                return lhs.offset < rhs.offset
            }
            .map(\.element.item)
    }

    private static func liveMatch(for item: TimelineItem, at index: Int, in live: [TimelineItem], fetched: [TimelineItem]) -> Int? {
        if let match = item.roomStanzaMatch(in: live) ?? item.roomArchiveMatch(in: live) { return match }
        guard let match = item.roomAuthoredMatch(in: live) else { return nil }
        // A reused alias must select a single counterpart in both lists.
        let counterpart = live[match].roomStanzaMatch(in: fetched) ?? live[match].roomAuthoredMatch(in: fetched)
        return counterpart == index ? match : nil
    }
}

/// Fetched thread histories, by thread. Kept apart from `TimelineStore`:
/// a thread page reaches arbitrarily far back, and mixing it into the
/// conversation timeline would move that timeline's paging cursor and read
/// cursor onto rows outside its loaded window.
@MainActor
@Observable
public final class ThreadHistoryStore {
    public enum State: Equatable, Sendable {
        case idle
        case loadingLatest
        case loadingOlder
        case ready(hasOlder: Bool)
        case failedLatest
        case failedOlder
    }

    private var histories: [ThreadKey: ThreadHistory] = [:]
    private var states: [ThreadKey: State] = [:]
    @ObservationIgnored private var archives: [ThreadKey: ThreadArchive] = [:]
    @ObservationIgnored private var queuedLatest: Set<ThreadKey> = []
    @ObservationIgnored private var rejectedCursors: [ThreadKey: String] = [:]
    @ObservationIgnored private var lastClosed: ThreadKey?
    @ObservationIgnored private var evictedLoads: Set<ThreadKey> = []

    public func state(for thread: ThreadKey) -> State {
        states[thread] ?? .idle
    }

    public func history(for thread: ThreadKey) -> ThreadHistory? {
        histories[thread]
    }

    func open(_ thread: ThreadKey) {
        if lastClosed == thread { lastClosed = nil }
        evictedLoads.remove(thread)
    }

    /// Keep the most recently closed thread for quick reopening and for
    /// sub-threads whose root is only in their parent's fetched history.
    func close(_ thread: ThreadKey) {
        queuedLatest.remove(thread)
        guard lastClosed != thread else { return }
        if let evicted = lastClosed {
            histories[evicted] = nil
            archives[evicted] = nil
            rejectedCursors[evicted] = nil
            // Keep the loading state until the request settles so reopening
            // can share a newest-page fetch already in flight.
            switch state(for: evicted) {
            case .loadingLatest, .loadingOlder: evictedLoads.insert(evicted)
            default: states[evicted] = nil
            }
        }
        lastClosed = thread
    }

    /// The root of `thread` as fetched: its own page's root, else a
    /// fetched thread of the room with that root among its replies (a
    /// sub-thread on a reply only a fetched page holds).
    public func fetchedRoot(of thread: ThreadKey) -> TimelineItem? {
        if let root = histories[thread]?.root {
            return root
        }
        for (key, history) in histories where key.room == thread.room {
            if let reply = history.replies.first(where: { $0.targetableIDs.contains(thread.threadID) }) {
                return reply
            }
        }
        return nil
    }

    func routeLiveMutation(_ mutation: MessageMutation, from message: WireMessage, in room: BareJID) {
        for thread in Array(archives.keys) where thread.room == room {
            guard var archive = archives[thread], let history = archive.ingest(mutation, from: message, for: thread) else { continue }
            archives[thread] = archive
            histories[thread] = history
        }
    }

    func callAnchors(in room: BareJID) -> [TimelineItem] {
        histories.compactMap { key, history in
            guard key.room == room, let root = history.root, root.callAnchor != nil else { return nil }
            return root
        }.sorted { $0.id < $1.id }
    }

    func beginLatest(_ thread: ThreadKey) -> Bool {
        switch state(for: thread) {
        case .loadingLatest: return false
        case .loadingOlder:
            queuedLatest.insert(thread)
            return false
        default:
            queuedLatest.remove(thread)
            states[thread] = .loadingLatest
            return true
        }
    }

    func beginQueuedLatest(_ thread: ThreadKey) -> Bool {
        queuedLatest.contains(thread) && beginLatest(thread)
    }

    func beginOlder(_ thread: ThreadKey) -> String? {
        switch state(for: thread) {
        case .ready(hasOlder: true), .failedOlder:
            guard let cursor = archives[thread]?.olderCursor else { return nil }
            states[thread] = .loadingOlder
            return cursor
        default: return nil
        }
    }

    func rejectCursor(_ cursor: String, for thread: ThreadKey) {
        guard !discardEvictedLoad(thread) else { return }
        // The current window is still on screen and can receive live
        // mutations while a usable replacement page is fetched.
        rejectedCursors[thread] = cursor
        states[thread] = .failedLatest
    }

    func finish(_ page: ArchivePage, before cursor: String?, for thread: ThreadKey, account: AccountIdentity) {
        guard !discardEvictedLoad(thread) else { return }
        let rejected = rejectedCursors[thread]
        guard cursor == nil || archives[thread] != nil,
              page.isComplete || rejected == nil || page.first != rejected else {
            fail(thread)
            return
        }
        var archive = archives[thread] ?? ThreadArchive(account: account)
        guard let history = archive.ingest(page, before: cursor, thread: thread, resetWindow: rejected != nil) else {
            fail(thread)
            return
        }
        archives[thread] = archive
        histories[thread] = history
        rejectedCursors[thread] = nil
        states[thread] = .ready(hasOlder: archive.olderCursor != nil)
    }

    func fail(_ thread: ThreadKey) {
        guard !discardEvictedLoad(thread) else { return }
        switch state(for: thread) {
        case .loadingLatest: states[thread] = .failedLatest
        case .loadingOlder: states[thread] = .failedOlder
        default: break
        }
    }

    func interruptLoads() {
        queuedLatest.removeAll()
        for thread in Array(states.keys) {
            fail(thread)
        }
    }

    func clear() {
        histories.removeAll()
        states.removeAll()
        archives.removeAll()
        queuedLatest.removeAll()
        rejectedCursors.removeAll()
        lastClosed = nil
        evictedLoads.removeAll()
    }

    private func discardEvictedLoad(_ thread: ThreadKey) -> Bool {
        guard evictedLoads.remove(thread) != nil else { return false }
        states[thread] = nil
        return true
    }
}
