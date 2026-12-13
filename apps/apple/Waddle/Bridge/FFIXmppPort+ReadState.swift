import Foundation
import WaddleKit

// MARK: - ArchivePort

extension FFIXmppPort {
    func fetchHistory(of conversation: ConversationID, before cursor: String?, max: Int) async throws -> ArchivePage {
        let jid = conversation.jid.description
        let limit = UInt32(clamping: max)
        let page = conversation.isRoom
            ? await client.fetchRoomHistory(roomJid: jid, maxMessages: limit, beforeId: cursor)
            : await client.fetchDmHistory(peerJid: jid, maxMessages: limit, beforeId: cursor)
        return try checked(page)
    }

    func fetchThreadHistory(in room: BareJID, threadID: String, before cursor: String?, max: Int) async throws -> ArchivePage {
        do {
            let page = try await client.fetchRoomThreadHistory(
                roomJid: room.description,
                threadId: threadID,
                maxMessages: UInt32(clamping: max),
                beforeId: cursor
            )
            return FFIInbound.archivePage(page, mediaOrigin: linkPreviewMediaOrigin)
        } catch WaddleError.Stanza(condition: "item-not-found", text: _) where cursor != nil {
            throw ArchiveCursorError.expired
        } catch {
            throw FFIOutbound.portError(error)
        }
    }

    func searchHistory(of conversation: ConversationID, query: String, max: Int) async throws -> ArchivePage {
        let jid = conversation.jid.description
        let limit = UInt32(clamping: max)
        let page = conversation.isRoom
            ? await client.searchRoomHistory(roomJid: jid, query: query, maxMessages: limit)
            : await client.searchDmHistory(peerJid: jid, query: query, maxMessages: limit)
        return try checked(page)
    }

    /// The FFI reports a failed query (no session, IQ error, timeout) as an
    /// empty, incomplete page with no RSM cursor. A real empty result is
    /// always `complete='true'` (XEP-0313, Requesting pages), so that shape
    /// is a failure.
    private func checked(_ page: WaddleMamPage) throws -> ArchivePage {
        if page.messages.isEmpty, page.firstId == nil, !page.isComplete {
            throw PortError.failed
        }
        return FFIInbound.archivePage(page, mediaOrigin: linkPreviewMediaOrigin)
    }
}

// MARK: - ReadStatePort

extension FFIXmppPort {
    func sendDisplayed(stanzaID: String, in conversation: ConversationID) async -> Bool {
        await client.sendDisplayed(peerJid: conversation.jid.description, stanzaId: stanzaID, audience: conversation.isRoom ? .muc : .direct)
    }

    func publishDisplayedCursor(_ cursor: DisplayedCursor) async -> Bool {
        await client.publishMdsDisplayed(
            chatJid: cursor.conversation.description,
            stanzaId: cursor.stanzaID,
            stanzaIdBy: cursor.stanzaIDBy.description
        )
    }

    func supportsDisplayedCursorPublish() async -> Bool {
        await client.supportsMdsPublishOptions()
    }

    func fetchDisplayedCursors() async throws -> [DisplayedCursor] {
        let entries = try await mappingPortErrors { try await client.fetchMdsDisplayed() }
        return entries.compactMap(FFIInbound.displayedCursor)
    }

    func subscribeDisplayedCursors() async -> Bool {
        await client.subscribeMdsDisplayed()
    }

    /// The cheap hydration shape: every conversation, no embedded bodies.
    func fetchInbox() async throws -> [InboxEntry] {
        let result = try await mappingPortErrors {
            try await client.fetchInbox(readFilter: .all, messageContent: .omit)
        }
        return result.conversations.compactMap(FFIInbound.inboxEntry)
    }

    func fetchDiscussions(_ query: DiscussionQuery, after cursor: String?) async throws -> DiscussionPage {
        let status: WaddleThreadStatusFilter = switch query.status {
        case .all: .all
        case .unread: .unread
        case .following: .following
        }
        let sort: WaddleThreadSort = switch query.sort {
        case .recent: .recent
        case .unread: .unread
        case .replies: .replies
        }
        let search = query.search.trimmingCharacters(in: .whitespacesAndNewlines)
        let page = try await mappingPortErrors {
            try await client.fetchThreads(
                status: status, sort: sort, search: search.isEmpty ? nil : search,
                channel: query.room?.description, pageSize: 50, afterCursor: cursor
            )
        }
        let entries = try page.entries.map { entry -> Discussion in
            guard let partner = BareJID(parsing: entry.channel), !entry.threadId.isEmpty else {
                throw PortError.failed
            }
            let title = [entry.threadTitle, entry.preview]
                .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
                .first { !$0.isEmpty } ?? "Thread"
            let call = entry.callThread.map { anchor in
                Discussion.Call(kind: anchor.kind == "muc" ? .room : .direct,
                                hasVideo: anchor.media.contains("video"), ended: entry.callThreadEnded != nil)
            }
            return Discussion(
                partner: partner, threadID: entry.threadId, title: title, author: entry.rootAuthor,
                lastActivity: FFIRFC3339.date(from: entry.lastActivity), unread: Int(entry.unread),
                replyCount: Int(entry.replyCount), call: call, lastStanzaID: entry.lastStanzaId
            )
        }
        return DiscussionPage(entries: entries, total: Int(clamping: page.total),
                              unreadThreads: Int(clamping: page.unreadThreads), nextCursor: page.nextCursor)
    }

    func markInboxRead(partner: BareJID, threadID: String?) async throws {
        try await mappingPortErrors { try await client.markInboxRead(partnerJid: partner.description, threadId: threadID) }
    }
}
