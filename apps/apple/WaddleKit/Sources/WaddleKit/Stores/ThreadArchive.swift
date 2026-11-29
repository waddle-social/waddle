import Foundation

/// One contiguous MAM window, kept in server order so a fresh suffix can
/// remove rows and mutations that no longer match the thread filter.
@MainActor
struct ThreadArchive {
    private let timeline: TimelineStore
    private var messages: [WireMessage] = []
    private var liveMutations: [LiveMutation] = []
    private var pendingMutations: [LiveMutation] = []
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
        return ThreadHistory.read(from: timeline.timeline(for: .room(thread.room)), thread: thread)
    }

    mutating func ingest(
        _ ranked: RankedMutation, stanzaID: String?, for thread: ThreadKey, isLoading: Bool
    ) -> ThreadHistory? {
        let conversation = ConversationID.room(thread.room)
        if let stanzaID, liveMutations.contains(where: { $0.stanzaID == stanzaID })
            || pendingMutations.contains(where: { $0.stanzaID == stanzaID })
            || messages.contains(where: { $0.identity.stanzaID(assignedBy: thread.room) == stanzaID }) {
            return nil
        }
        let live = LiveMutation(ranked: ranked, stanzaID: stanzaID)
        guard timeline.apply(ranked, in: conversation, parkIfUnloaded: false) else {
            if isLoading { pendingMutations.append(live) }
            return nil
        }
        liveMutations.append(live)
        return ThreadHistory.read(from: timeline.timeline(for: conversation), thread: thread)
    }

    mutating func discardPendingMutations() {
        pendingMutations.removeAll()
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
        func isArchived(_ live: LiveMutation) -> Bool {
            live.stanzaID.map(archivedStanzaIDs.contains) == true
        }
        // Once a live mutation has an archive record, its wire stamp and
        // server order take precedence even if its page arrived backwards.
        if replacesWindow || liveMutations.contains(where: isArchived) {
            // Archive orders precede the live orders assigned in the room.
            timeline.clear()
            timeline.prependArchive(contentsOf: messages)
            liveMutations.removeAll(where: isArchived)
            for live in liveMutations { timeline.apply(live.ranked, in: conversation) }
        } else if !records.isEmpty {
            timeline.prependArchive(contentsOf: records)
        }
        // A mutation received during the request may name a row just loaded.
        // Only keep it in this window's journal if the reducer uses it.
        for live in pendingMutations where !isArchived(live) {
            if timeline.apply(live.ranked, in: conversation, parkIfUnloaded: false) {
                liveMutations.append(live)
            }
        }
        discardPendingMutations()
    }

    private func uniqueRecords(_ page: [WireMessage], knownUIDs: inout Set<String>) -> [WireMessage] {
        page.filter { message in
            message.archiveUID.map { knownUIDs.insert($0).inserted } ?? true
        }
    }

    private struct LiveMutation {
        let ranked: RankedMutation
        let stanzaID: String?
    }
}

extension WireMessage {
    var archiveUID: String? {
        guard case let .archive(uid) = source, !uid.isEmpty else { return nil }
        return uid
    }
}
