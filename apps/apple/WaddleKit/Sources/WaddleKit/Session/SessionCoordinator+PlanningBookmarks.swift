import Foundation

extension SessionCoordinator {
    public func refreshPlanningBookmarks() async throws {
        async let invitations: Void = retryPendingPlanningInvitations()
        do {
            try await loadPlanningBookmarks()
        } catch {
            await invitations
            throw error
        }
        await invitations
    }

    private func loadPlanningBookmarks() async throws {
        let ticket = planning.beginBookmarkRefresh()
        let epoch = connectionEpoch
        let revisions = history.roomRevisions
        let bookmarks = try await whileOnline { try await port.fetchPlanningBookmarks() }
        let candidates = bookmarks.filter { $0.room.isPlanningRoom }
        var readable: [PlanningBookmark] = []
        for bookmark in candidates {
            guard !Task.isCancelled, epoch == connectionEpoch, planning.isCurrentBookmarkRefresh(ticket) else { return }
            let room = bookmark.room
            do {
                try await verifyPlanningService(of: room)
                _ = try await verifiedPlanningItems(in: room)
                guard !Task.isCancelled, epoch == connectionEpoch, planning.isCurrentBookmarkRefresh(ticket) else { return }
                guard revisions[room] == history.roomRevisions[room] else { continue }
                planning.restoreAccess(to: room)
                readable.append(bookmark)
            } catch is PlanningReadError {
                continue // The gated read already handled any current denial.
            } catch {
                // Keep a route back to a known workspace while its metadata cannot be read.
                if planning.bookmarks.contains(where: { $0.room == room }) {
                    readable.append(bookmark.withoutPrivateTitle())
                }
            }
        }
        guard !Task.isCancelled, epoch == connectionEpoch else { return }
        planning.loadBookmarks(readable, at: ticket)
    }

    /// Disable automatic joins and alerts for a saved workspace after a confirmed loss of access.
    func reconcileRevokedPlanningBookmark(in room: BareJID) {
        let epoch = connectionEpoch
        Task { [weak self] in
            guard let self else { return }
            try? await afterEarlierBookmarkWrites(to: .room(room)) { [self] in
                guard !isStopped, epoch == connectionEpoch, planning.isRevoked(room) else { return }
                let stored = try await whileOnline { try await port.fetchPlanningBookmarks() }
                guard stored.contains(where: { $0.room == room && !$0.hasLeft }), planning.isRevoked(room) else { return }
                try await whileOnline { try await port.setRoomMembership(.left, of: room, name: nil) }
            }
        }
    }

    /// An explicit open after a fresh authorised read may rejoin a saved, left workspace.
    func planningBookmarkRestoringMembership(in room: BareJID, ticket: UUID) async throws -> PlanningBookmark? {
        var saved: PlanningBookmark?
        try await afterEarlierBookmarkWrites(to: .room(room)) { [self] in
            try requirePlanningOperation(ticket, in: room)
            let stored = try await whileOnline { try await port.fetchPlanningBookmarks() }
            try requirePlanningOperation(ticket, in: room)
            let bookmark = stored.first { $0.room == room }
            if bookmark?.hasLeft == true {
                try await whileOnline {
                    try await port.setRoomMembership(.joined(notifyMode: .never), of: room, name: nil)
                }
                try requirePlanningOperation(ticket, in: room)
            }
            if directory.hasLeft(room) {
                directory.remove(room)
                directoryMutations.append(.remove(room))
            }
            if let bookmark, bookmark.hasLeft {
                saved = PlanningBookmark(
                    room: room, name: bookmark.name, mode: bookmark.mode,
                    showsMessagesInPush: bookmark.showsMessagesInPush, autojoin: true
                )
            } else {
                saved = bookmark
            }
        }
        return saved
    }

    public func savePlanningSpace(_ room: BareJID) async throws {
        try await withPlanningWorkspace(in: room) { _, ticket in
            try await storePlanningBookmark(in: room, ticket: ticket)
        }
    }

    public func setPlanningNotifications(_ mode: NotifyMode, in room: BareJID) async throws {
        try await withPlanningWorkspace(in: room) { _, ticket in
            try await storePlanningBookmark(in: room, mode: mode, ticket: ticket)
        }
    }

    public func openPlanningChat(_ room: BareJID) async throws -> ConversationID {
        try await withPlanningWorkspace(in: room) { _, ticket in
            do {
                _ = try await verifiedPlanningItems(in: room)
            } catch {
                throw handlingPlanningReadFailure(error, in: room, ticket: ticket)
            }
            try requirePlanningOperation(ticket, in: room)
            // A hidden room needs an existing bookmark for topology to query its disco#info.
            // Require fresh admission before creating an autojoin bookmark here.
            let topology = try await whileOnline { try await port.discoverTopology().get() }
            try requirePlanningOperation(ticket, in: room)
            guard let channel = topology.channels.first(where: { $0.roomJID == room }),
                  channel.membersOnly == true, !channel.isGroupDM, !channel.hasLeft
            else { throw PortError.rejected }
            try await storePlanningBookmark(in: room, ticket: ticket)
            try requirePlanningOperation(ticket, in: room)
            _ = try planningAffiliation(in: room)
            upsertChannel(channel)
            onDemandRooms.insert(room)
            return .room(room)
        }
    }

    private func storePlanningBookmark(in room: BareJID, mode: NotifyMode? = nil, ticket: UUID) async throws {
        let conversation = ConversationID.room(room)
        try await afterEarlierBookmarkWrites(to: conversation) { [self] in
            try requirePlanningOperation(ticket, in: room)
            let known = try await whileOnline { try await port.fetchPlanningBookmarks() }
            try requirePlanningOperation(ticket, in: room)
            let workspace = try currentPlanningWorkspace(in: room)
            let bookmark = known.first { $0.room == room }
            guard bookmark?.hasLeft != true else { throw PortError.rejected }
            if mode == nil, let bookmark {
                planning.storeBookmark(bookmark)
                directory.setStoredNotifyMode(bookmark.mode, for: conversation)
                directory.setShowsMessagesInPush(bookmark.showsMessagesInPush, for: conversation)
                return
            }
            // The FFI requires a preview value. Use the bookmark just fetched
            // after earlier local writes, and leave any existing name to its merge.
            let name = bookmark == nil ? workspace.event?.title : nil
            let newMode = mode ?? workspace.notifyMode
            let saved = try await whileOnline {
                try await port.savePlanningBookmark(
                    for: room, name: name, mode: newMode, showsMessagesInPush: bookmark?.showsMessagesInPush ?? false
                )
            }
            try requirePlanningOperation(ticket, in: room)
            planning.storeBookmark(saved)
            directory.setStoredNotifyMode(saved.mode, for: conversation)
            directory.setShowsMessagesInPush(saved.showsMessagesInPush, for: conversation)
        }
    }
}
