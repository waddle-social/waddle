import Foundation

/// One contiguous MAM window, kept in server order so a fresh suffix can
/// remove rows and mutations that no longer match the thread filter.
@MainActor
struct ThreadArchive {
    private let timeline: TimelineStore
    private var messages: [WireMessage] = []
    private var liveMutations: [LiveMutation] = []
    private var removedReplies = ThreadHistory.RemovedReplies()
    private var cursors: Set<String> = []
    private(set) var olderCursor: String?

    init(account: AccountIdentity) {
        timeline = TimelineStore(threadArchiveFor: account)
    }

    mutating func ingest(_ page: ArchivePage, before cursor: String?, thread: ThreadKey, resetWindow: Bool = false) -> ThreadHistory? {
        let first = page.first.flatMap { $0.isEmpty ? nil : $0 }
        if !page.isComplete {
            guard let first, cursor == nil || !cursors.contains(first) else { return nil }
        }

        if cursor == nil {
            refresh(page, first: first, thread: thread, resetWindow: resetWindow)
        } else {
            var knownUIDs = Set(messages.compactMap(\.archiveUID))
            let older = uniqueRecords(page.messages, knownUIDs: &knownUIDs)
            messages.insert(contentsOf: older, at: 0)
            timeline.prependArchive(contentsOf: older)
            olderCursor = page.isComplete ? nil : first
        }
        if let first { cursors.insert(first) }
        return history(for: thread)
    }

    mutating func ingest(_ mutation: MessageMutation, from message: WireMessage, for thread: ThreadKey) -> ThreadHistory? {
        let stanzaID = message.identity.stanzaID(assignedBy: thread.room)
        if let stanzaID, liveMutations.contains(where: { $0.stanzaID == stanzaID })
            || messages.contains(where: { $0.identity.stanzaID(assignedBy: thread.room) == stanzaID }) {
            return nil
        }
        let live = LiveMutation(mutation: mutation, stanzaID: stanzaID, timestamp: message.timestamp ?? Date())
        guard live.apply(to: timeline, room: thread.room) else { return nil }
        liveMutations.append(live)
        return history(for: thread)
    }

    private mutating func refresh(_ page: ArchivePage, first: String?, thread: ThreadKey, resetWindow: Bool) {
        var incomingUIDs: Set<String> = []
        let fresh = uniqueRecords(page.messages, knownUIDs: &incomingUIDs)
        let firstShared = messages.firstIndex { $0.archiveUID.map(incomingUIDs.contains) == true }
        // A complete page covers the whole archive. For an overlapping
        // incomplete page, keep the confirmed prefix before its first UID.
        // If the fresh start precedes the retained window, it covers it all:
        // Waddle appends new UIDs and scrubs existing rows in place. If the
        // bridge skipped the first result, the first shared UID is all we can prove.
        let start = if page.isComplete {
            0
        } else if let knownFirst = messages.firstIndex(where: { $0.archiveUID == first }) {
            knownFirst
        } else if let first, !incomingUIDs.contains(first) {
            firstShared ?? 0
        } else {
            0
        }
        if page.isComplete || firstShared != nil {
            for previous in messages.dropFirst(start) where previous.thread == thread.threadID {
                guard let uid = previous.archiveUID, !incomingUIDs.contains(uid) else { continue }
                removedReplies.room = thread.room
                removedReplies.archiveUIDs.insert(uid)
                if let stanzaID = previous.identity.stanzaID(assignedBy: thread.room) {
                    removedReplies.stanzaIDs.insert(stanzaID)
                }
            }
        }
        let prefixCount = resetWindow ? 0 : start
        if prefixCount == 0 {
            olderCursor = page.isComplete ? nil : first
            cursors.removeAll()
        }

        let reconciled = Array(messages.prefix(prefixCount)) + fresh
        guard messages != reconciled else { return }
        messages = reconciled
        timeline.clear()
        timeline.ingest(contentsOf: messages)
        let archivedStanzaIDs = Set(messages.compactMap { $0.identity.stanzaID(assignedBy: thread.room) })
        liveMutations = liveMutations.filter { live in
            guard live.stanzaID.map({ !archivedStanzaIDs.contains($0) }) ?? true else { return false }
            return live.apply(to: timeline, room: thread.room)
        }
    }

    private func history(for thread: ThreadKey) -> ThreadHistory {
        var history = ThreadHistory.read(from: timeline.timeline(for: .room(thread.room)), thread: thread)
        history.removedReplies = removedReplies
        return history
    }

    private func uniqueRecords(_ page: [WireMessage], knownUIDs: inout Set<String>) -> [WireMessage] {
        page.filter { message in
            message.archiveUID.map { knownUIDs.insert($0).inserted } ?? true
        }
    }

    private struct LiveMutation {
        let mutation: MessageMutation
        let stanzaID: String?
        let timestamp: Date

        @MainActor
        func apply(to timeline: TimelineStore, room: BareJID) -> Bool {
            timeline.applyMutationToLoadedTarget(mutation, in: .room(room), timestamp: timestamp)
        }
    }
}

private extension WireMessage {
    var archiveUID: String? {
        guard case let .archive(uid) = source, !uid.isEmpty else { return nil }
        return uid
    }
}
