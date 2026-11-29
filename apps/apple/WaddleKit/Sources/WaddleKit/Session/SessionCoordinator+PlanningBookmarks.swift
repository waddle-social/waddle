import Foundation

extension SessionCoordinator {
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
            try await storePlanningBookmark(in: room, ticket: ticket)
            try requirePlanningOperation(ticket, in: room)
            try await joinPlanningRoom(room)
            try requirePlanningOperation(ticket, in: room)
            if directory.channel(for: room) == nil {
                upsertChannel(
                    Channel(
                        roomJID: room, name: room.description,
                        autojoin: false, membersOnly: true
                    ))
            }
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
            if mode == nil, let bookmark {
                planning.storeBookmark(bookmark)
                directory.setStoredNotifyMode(bookmark.mode, for: conversation)
                directory.setShowsMessagesInPush(bookmark.showsMessagesInPush, for: conversation)
                return
            }
            let name = bookmark?.name ?? workspace.event?.title
            let newMode = mode ?? .onMention
            let showsMessages = bookmark?.showsMessagesInPush ?? false
            try await whileOnline {
                try await port.savePlanningBookmark(
                    for: room, name: name, mode: newMode, showsMessagesInPush: showsMessages
                )
            }
            try requirePlanningOperation(ticket, in: room)
            planning.storeBookmark(
                PlanningBookmark(
                    room: room, name: name, mode: newMode, showsMessagesInPush: showsMessages
                ))
            directory.setNotifyMode(newMode, for: conversation)
            directory.setShowsMessagesInPush(showsMessages, for: conversation)
        }
    }
}
