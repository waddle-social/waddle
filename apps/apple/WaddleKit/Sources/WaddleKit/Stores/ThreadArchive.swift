import Foundation

/// One contiguous MAM window, kept in server order so a fresh suffix can
/// remove rows and mutations that no longer match the thread filter.
@MainActor
struct ThreadArchive {
    private let timeline: TimelineStore
    private var messages: [WireMessage] = []
    private var liveMutations: [RankedMutation] = []
    private var pendingMutations: [RankedMutation] = []
    private var cursors: Set<String> = []
    private var freshOlderCountAfterGap: Int?
    private(set) var olderCursor: String?
    var needsRefresh: Bool { freshOlderCountAfterGap != nil }

    init(account: AccountIdentity) {
        timeline = TimelineStore(threadArchiveFor: account)
    }

    mutating func ingest(
        _ page: ArchivePage, before cursor: String?, thread: ThreadKey, resetWindow: Bool, roomTimeline: TimelineStore
    ) -> ThreadHistory? {
        let first = page.first.flatMap { $0.isEmpty ? nil : $0 }
        if !page.isComplete {
            guard let first, cursor == nil || !cursors.contains(first) else { return nil }
        }

        if cursor == nil {
            refresh(page, first: first, thread: thread, resetWindow: resetWindow, roomTimeline: roomTimeline)
        } else {
            var knownUIDs = Set(messages.compactMap(\.archiveUID))
            let older = uniqueRecords(page.messages, knownUIDs: &knownUIDs)
            messages.insert(contentsOf: older, at: 0)
            freshOlderCountAfterGap? += older.count
            reduce(older, in: thread.room, replacesWindow: false)
            olderCursor = page.isComplete ? nil : first
        }
        if let first { cursors.insert(first) }
        let conversation = ConversationID.room(thread.room)
        replayPendingMutations(in: conversation, roomTimeline: roomTimeline)
        return ThreadHistory.read(from: timeline.timeline(for: conversation), thread: thread)
    }

    mutating func ingest(
        _ ranked: RankedMutation, for thread: ThreadKey, isLoading: Bool
    ) -> ThreadHistory? {
        let conversation = ConversationID.room(thread.room)
        if let stanzaID = ranked.roomStanzaID, liveMutations.contains(where: { $0.roomStanzaID == stanzaID })
            || pendingMutations.contains(where: { $0.roomStanzaID == stanzaID })
            || messages.contains(where: { $0.identity.stanzaID(assignedBy: thread.room) == stanzaID }) {
            return nil
        }
        guard timeline.apply(ranked, in: conversation, parkIfUnloaded: false) else {
            if isLoading { pendingMutations.append(ranked) }
            return nil
        }
        liveMutations.append(ranked)
        return ThreadHistory.read(from: timeline.timeline(for: conversation), thread: thread)
    }

    mutating func discardPendingMutations() {
        pendingMutations.removeAll()
    }

    mutating func markStale() {
        freshOlderCountAfterGap = 0
    }

    private mutating func refresh(
        _ page: ArchivePage, first: String?, thread: ThreadKey, resetWindow: Bool, roomTimeline: TimelineStore
    ) {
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
            let removed = messages.dropFirst(start).filter { previous in
                previous.thread == thread.threadID && previous.archiveUID.map { !incomingUIDs.contains($0) } == true
            }
            roomTimeline.confirmThreadRemovals(removed, in: thread)
        }
        // A stream gap may hide retractions before the page's first UID.
        // Keep the prefix only if it is covered by paging on this stream.
        let stalePrefix = freshOlderCountAfterGap.map { $0 < start } ?? false
        let prefixCount = resetWindow || stalePrefix ? 0 : start
        freshOlderCountAfterGap = nil
        if prefixCount == 0 {
            olderCursor = page.isComplete ? nil : first
            cursors.removeAll()
        }

        let reconciled = Array(messages.prefix(prefixCount)) + fresh
        let changed = messages != reconciled
        messages = reconciled
        reduce(changed ? reconciled : [], in: thread.room, replacesWindow: changed)
    }

    private mutating func reduce(_ records: [WireMessage], in room: BareJID, replacesWindow: Bool) {
        let conversation = ConversationID.room(room)
        let archivedStanzaIDs = Set(records.compactMap { $0.identity.stanzaID(assignedBy: room) })
        func isArchived(_ live: RankedMutation) -> Bool {
            live.roomStanzaID.map(archivedStanzaIDs.contains) == true
        }
        // Once a live mutation has an archive record, its wire stamp and
        // server order take precedence even if its page arrived backwards.
        if replacesWindow || liveMutations.contains(where: isArchived) {
            // Archive orders precede the live orders assigned in the room.
            timeline.clear()
            timeline.prependArchive(contentsOf: messages)
            liveMutations.removeAll(where: isArchived)
            for live in liveMutations { timeline.apply(live, in: conversation) }
        } else if !records.isEmpty {
            timeline.prependArchive(contentsOf: records)
        }
    }

    private mutating func replayPendingMutations(in conversation: ConversationID, roomTimeline: TimelineStore) {
        // The room keeps mutations for unloaded targets even between page
        // requests. Keep them in the thread's journal once their target loads.
        let pending = pendingMutations + roomTimeline.parkedMutations(in: conversation)
        discardPendingMutations()
        guard !pending.isEmpty else { return }
        var applied = Set(liveMutations)
        var knownStanzaIDs = Set(liveMutations.compactMap(\.roomStanzaID))
        knownStanzaIDs.formUnion(messages.lazy.compactMap { $0.identity.stanzaID(assignedBy: conversation.jid) })
        for mutation in pending.sorted(by: RankedMutation.precedes) {
            guard !applied.contains(mutation), mutation.roomStanzaID.map(knownStanzaIDs.contains) != true,
                  timeline.apply(mutation, in: conversation, parkIfUnloaded: false) else { continue }
            liveMutations.append(mutation)
            applied.insert(mutation)
            if let id = mutation.roomStanzaID { knownStanzaIDs.insert(id) }
        }
    }

    private func uniqueRecords(_ page: [WireMessage], knownUIDs: inout Set<String>) -> [WireMessage] {
        page.filter { message in
            message.archiveUID.map { knownUIDs.insert($0).inserted } ?? true
        }
    }
}

extension WireMessage {
    var archiveUID: String? {
        guard case let .archive(uid) = source, !uid.isEmpty else { return nil }
        return uid
    }
}
