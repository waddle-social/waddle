import Foundation
import Observation

/// One room thread as fetched with the Waddle MAM thread filter: its root
/// (the filter includes it) and its replies, oldest first. The filter
/// matches the thread id only, so a page holds no sub-thread messages;
/// should one arrive, it stays out of `replies`.
public struct ThreadHistory: Equatable, Sendable {
    public var root: TimelineItem?
    public var replies: [TimelineItem]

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

    /// Live replies from the conversation timeline plus fetched ones it
    /// does not have, oldest first. A live row wins over its fetched copy,
    /// matched by room stanza ID, by the room archive's ID, or by an
    /// unambiguous verified author alias.
    public static func merged(live: [TimelineItem], fetched: [TimelineItem]) -> [TimelineItem] {
        let missing = fetched.indices.compactMap { index -> TimelineItem? in
            let item = fetched[index]
            if item.roomStanzaMatch(in: live) != nil { return nil }
            if item.roomArchiveMatch(in: live) != nil { return nil }

            guard let liveIndex = item.roomAuthoredMatch(in: live) else { return item }
            let liveItem = live[liveIndex]
            // A reused alias must select a single counterpart in both lists.
            let fetchedMatch = liveItem.roomStanzaMatch(in: fetched) ?? liveItem.roomAuthoredMatch(in: fetched)
            return fetchedMatch == index ? nil : item
        }
        guard !missing.isEmpty else { return live }
        return (live + missing).enumerated()
            .sorted { lhs, rhs in
                lhs.element.sentAt == rhs.element.sentAt
                    ? lhs.offset < rhs.offset
                    : lhs.element.sentAt < rhs.element.sentAt
            }
            .map(\.element)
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

    public func state(for thread: ThreadKey) -> State {
        states[thread] ?? .idle
    }

    public func history(for thread: ThreadKey) -> ThreadHistory? {
        histories[thread]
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

    func callAnchors(in room: BareJID) -> [TimelineItem] {
        histories.compactMap { key, history in
            guard key.room == room, let root = history.root, root.callAnchor != nil else { return nil }
            return root
        }.sorted { $0.id < $1.id }
    }

    func beginLatest(_ thread: ThreadKey) -> Bool {
        switch state(for: thread) {
        case .loadingLatest, .loadingOlder: return false
        default:
            states[thread] = .loadingLatest
            return true
        }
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

    func restartAfterExpiredCursor(_ thread: ThreadKey) {
        archives[thread] = nil
        states[thread] = .loadingLatest
    }

    func finish(_ page: ArchivePage, before cursor: String?, for thread: ThreadKey, account: AccountIdentity) {
        var archive = archives[thread] ?? ThreadArchive(account: account)
        guard let history = archive.ingest(page, before: cursor, thread: thread) else {
            fail(thread)
            return
        }
        archives[thread] = archive
        histories[thread] = history
        states[thread] = .ready(hasOlder: archive.olderCursor != nil)
    }

    func fail(_ thread: ThreadKey) {
        switch state(for: thread) {
        case .loadingLatest: states[thread] = .failedLatest
        case .loadingOlder: states[thread] = .failedOlder
        default: break
        }
    }

    func interruptLoads() {
        for thread in Array(states.keys) {
            fail(thread)
        }
    }

    func clear() {
        histories.removeAll()
        states.removeAll()
        archives.removeAll()
    }
}
