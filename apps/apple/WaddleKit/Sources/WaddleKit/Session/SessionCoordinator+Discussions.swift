extension SessionCoordinator {
    /// A global discussion can be missing from the hydrated inbox, e.g.
    /// when the discussion list was fetched more recently than the badges.
    public func markDiscussionRead(_ discussion: Discussion) async throws {
        guard connection == .online, !isStopped, !Task.isCancelled else { throw PortError.notConnected }
        // A scoped IQ clears the whole row. If a push now names another
        // message, only proceed when the global list is demonstrably newer.
        if let current = inbox.entry(for: discussion.partner, threadID: discussion.threadID),
           current.lastStanzaID != discussion.lastStanzaID {
            guard let latest = discussion.lastActivity, let cached = current.lastUpdatedDate, latest > cached
            else { throw PortError.rejected }
        }
        let key = InboxReadKey(partner: discussion.partner, threadID: discussion.threadID)
        unread.clearThread(ThreadKey(room: discussion.partner, threadID: discussion.threadID))
        let covered = inbox.markRead(discussion.partner, threadID: discussion.threadID)
        guard await sendInboxRead(key, covering: covered) else { throw PortError.failed }
    }

    /// Capture the complete list before changing its unread filter. A failed
    /// page must not silently turn the operation into a partial room read.
    public func markRoomAndDiscussionsRead(_ room: BareJID) async throws {
        let epoch = connectionEpoch
        func checkRoom() throws {
            guard !Task.isCancelled, !isStopped, epoch == connectionEpoch, connection == .online,
                  directory.isRoom(room), !directory.hasLeft(room), !destroyedRooms.contains(room)
            else { throw PortError.notConnected }
        }
        try checkRoom()
        let initial = unreadSections(in: room)
        let query = DiscussionQuery(status: .unread, room: room)
        var cursor: String?
        var cursors: Set<String> = []
        var seen: Set<Discussion.ID> = []
        var rows: [Discussion] = []
        repeat {
            let page = try await port.fetchDiscussions(query, after: cursor)
            try checkRoom()
            for row in page.entries {
                guard row.partner == room, !row.threadID.isEmpty else { throw PortError.failed }
                if row.unread > 0, seen.insert(row.id).inserted { rows.append(row) }
            }
            cursor = page.nextCursor
            if let cursor, cursor.isEmpty || !cursors.insert(cursor).inserted { throw PortError.failed }
        } while cursor != nil

        // The IQ marks an entire row. Never clear arrivals that changed our
        // local snapshot while we were paging or awaiting another read.
        guard unreadSections(in: room) == initial else { throw PortError.rejected }
        let expected = Dictionary(uniqueKeysWithValues: initial.map { ($0.threadID, $0) })
        for row in rows {
            let thread = ThreadKey(room: room, threadID: row.threadID)
            let before = expected[row.threadID]
            guard unread.threadCount(for: thread) == (before?.unread ?? 0),
                  before == nil || (unread.readRevision(for: room, threadID: row.threadID) == before?.readRevision
                      && inbox.entry(for: room, threadID: row.threadID)?.lastStanzaID == before?.lastStanzaID)
            else { throw PortError.rejected }
            try await markDiscussionRead(row)
            try checkRoom()
        }
        guard unreadSections(in: room).first(where: { $0.threadID == nil }) == expected[nil]
        else { throw PortError.rejected }
        await markDisplayed(.room(room))
        try checkRoom()
        if refusedInboxReads[InboxReadKey(partner: room, threadID: nil)] != nil { throw PortError.rejected }
        await refreshUnreadOverview()
    }

    public func conversation(for discussion: Discussion) -> ConversationID? {
        let partner = discussion.partner
        guard !destroyedRooms.contains(partner), !directory.hasLeft(partner) else { return nil }
        if directory.isRoom(partner) { return .room(partner) }
        let kind = inbox.entry(for: partner, threadID: discussion.threadID)?.kind ?? inbox.entry(for: partner)?.kind
        if kind == .direct || discussion.call?.kind == .direct { return .direct(partner) }
        if kind == .room || discussion.call?.kind == .room { return .room(partner) }
        return nil
    }

    /// The query reports a call, but only the independently observed room
    /// announcement can establish that this exact discussion is still live.
    public func joinableAnnouncement(for discussion: Discussion) -> TimelineItem? {
        guard let call = discussion.call, call.kind == .room, !call.ended,
              let root = threadRoot(of: discussion.threadID, in: .room(discussion.partner)),
              root.message.thread == discussion.threadID, callAnchorCard(for: root)?.action == .join
        else { return nil }
        return root
    }
}
