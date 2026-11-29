import Foundation

/// One contiguous MAM window, kept in server order so a fresh suffix can
/// remove rows and mutations that no longer match the thread filter.
@MainActor
struct ThreadArchive {
    private let timeline: TimelineStore
    private var messages: [WireMessage] = []
    private var mutationsOutsideWindow: [RankedMutation] = []
    private var pendingMutations: [RankedMutation] = []
    private var cursors: Set<String> = []
    private(set) var olderCursor: String?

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
            reduce(older, in: thread.room, replacesWindow: false)
            olderCursor = page.isComplete ? nil : first
        }
        if let first { cursors.insert(first) }
        let conversation = ConversationID.room(thread.room)
        replayPendingMutations(in: thread, roomTimeline: roomTimeline)
        if olderCursor == nil { roomTimeline.reconcileCompleteThread(messages, in: thread) }
        return ThreadHistory.read(from: timeline.timeline(for: conversation), thread: thread)
    }

    mutating func ingest(
        _ ranked: RankedMutation, for thread: ThreadKey, isLoading: Bool
    ) -> ThreadHistory? {
        let conversation = ConversationID.room(thread.room)
        guard !mutationsOutsideWindow.contains(where: { $0.isSameRecord(as: ranked) }),
              !pendingMutations.contains(where: { $0.isSameRecord(as: ranked) }),
              !messages.contains(where: { ranked.matches($0, in: thread.room) }) else { return nil }
        guard timeline.apply(ranked, in: conversation, parkIfUnloaded: false) else {
            if isLoading { pendingMutations.append(ranked) }
            return nil
        }
        mutationsOutsideWindow.append(ranked)
        return ThreadHistory.read(from: timeline.timeline(for: conversation), thread: thread)
    }

    mutating func discardPendingMutations() {
        pendingMutations.removeAll()
    }

    func invalidate(in thread: ThreadKey, roomTimeline: TimelineStore) {
        let conversation = ConversationID.room(thread.room)
        let history = ThreadHistory.read(from: timeline.timeline(for: conversation), thread: thread)
        roomTimeline.unverifyThreadReplies(history.replies, in: thread)
    }

    func retainResidentReplies(_ replies: [TimelineItem], in thread: ThreadKey, roomTimeline: TimelineStore) {
        roomTimeline.retainThreadReplacements(from: timeline, replies: replies, in: thread)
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
        let prefixCount = resetWindow ? 0 : start
        if prefixCount == 0 {
            if !page.isComplete, firstShared == nil || resetWindow {
                invalidate(in: thread, roomTimeline: roomTimeline)
            }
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
        let archivedUIDs = Set(records.compactMap(\.archiveUID))
        func isArchived(_ mutation: RankedMutation) -> Bool {
            mutation.roomStanzaID.map(archivedStanzaIDs.contains) == true
                || mutation.archiveUID.map(archivedUIDs.contains) == true
        }
        // Once a live mutation has an archive record, its wire stamp and
        // server order take precedence even if its page arrived backwards.
        if replacesWindow || mutationsOutsideWindow.contains(where: isArchived) {
            // Archive orders precede the live orders assigned in the room.
            timeline.clear()
            timeline.prependArchive(contentsOf: messages)
            mutationsOutsideWindow.removeAll(where: isArchived)
            for mutation in mutationsOutsideWindow { timeline.apply(mutation, in: conversation) }
        } else if !records.isEmpty {
            timeline.prependArchive(contentsOf: records)
        }
    }

    private mutating func replayPendingMutations(in thread: ThreadKey, roomTimeline: TimelineStore) {
        // The room keeps current mutations even between page requests.
        // Keep them in the thread's journal once their target loads.
        let pending = pendingMutations + roomTimeline.threadMutations(in: thread)
        discardPendingMutations()
        guard !pending.isEmpty else { return }
        let conversation = ConversationID.room(thread.room)
        var applied = Set(mutationsOutsideWindow)
        var knownUIDs = Set(mutationsOutsideWindow.compactMap(\.archiveUID))
        knownUIDs.formUnion(messages.lazy.compactMap(\.archiveUID))
        var knownStanzaIDs = Set(mutationsOutsideWindow.compactMap(\.roomStanzaID))
        knownStanzaIDs.formUnion(messages.lazy.compactMap { $0.identity.stanzaID(assignedBy: conversation.jid) })
        for mutation in pending.sorted(by: RankedMutation.precedes) {
            guard !applied.contains(mutation), mutation.roomStanzaID.map(knownStanzaIDs.contains) != true,
                  mutation.archiveUID.map(knownUIDs.contains) != true,
                  timeline.apply(mutation, in: conversation, parkIfUnloaded: false) else { continue }
            mutationsOutsideWindow.append(mutation)
            applied.insert(mutation)
            if let id = mutation.roomStanzaID { knownStanzaIDs.insert(id) }
            if let uid = mutation.archiveUID { knownUIDs.insert(uid) }
        }
    }

    private func uniqueRecords(_ page: [WireMessage], knownUIDs: inout Set<String>) -> [WireMessage] {
        page.filter { message in
            message.archiveUID.map { knownUIDs.insert($0).inserted } ?? true
        }
    }
}

private extension RankedMutation {
    func matches(_ record: WireMessage, in room: BareJID) -> Bool {
        (roomStanzaID != nil && roomStanzaID == record.identity.stanzaID(assignedBy: room))
            || (archiveUID != nil && archiveUID == record.archiveUID)
    }
}

extension WireMessage {
    var archiveUID: String? {
        guard case let .archive(uid) = source, !uid.isEmpty else { return nil }
        return uid
    }
}
