import Foundation
import Observation

/// The server applies filters and sort before paging. Following means
/// discussions with no outstanding unread replies on this service.
public struct DiscussionQuery: Hashable, Sendable {
    public enum Status: Hashable, Sendable { case all, unread, following }
    public enum Sort: Hashable, Sendable { case recent, unread, replies }

    public var status: Status
    public var sort: Sort
    public var search: String
    public var room: BareJID?

    public init(status: Status = .all, sort: Sort = .recent, search: String = "", room: BareJID? = nil) {
        self.status = status
        self.sort = sort
        self.search = search
        self.room = room
    }
}

public struct Discussion: Identifiable, Sendable {
    public struct ID: Hashable, Sendable {
        let partner: BareJID
        let thread: String
    }

    public struct Call: Sendable {
        public let kind: ConversationKind
        public let hasVideo: Bool
        public let ended: Bool

        public init(kind: ConversationKind, hasVideo: Bool, ended: Bool) {
            self.kind = kind
            self.hasVideo = hasVideo
            self.ended = ended
        }
    }

    public let partner: BareJID
    public let threadID: String
    public let title: String
    public let author: String?
    public let lastActivity: Date?
    public let unread: Int
    public let replyCount: Int
    public let call: Call?
    public let lastStanzaID: String?
    public var id: ID { ID(partner: partner, thread: threadID) }

    public init(partner: BareJID, threadID: String, title: String, author: String?, lastActivity: Date?,
                unread: Int, replyCount: Int, call: Call?, lastStanzaID: String? = nil) {
        self.partner = partner
        self.threadID = threadID
        self.title = title
        self.author = author
        self.lastActivity = lastActivity
        self.unread = unread
        self.replyCount = replyCount
        self.call = call
        self.lastStanzaID = lastStanzaID
    }
}

public struct DiscussionPage: Sendable {
    public let entries: [Discussion]
    public let total: Int
    public let unreadThreads: Int
    public let nextCursor: String?

    public init(entries: [Discussion], total: Int, unreadThreads: Int, nextCursor: String?) {
        self.entries = entries
        self.total = total
        self.unreadThreads = unreadThreads
        self.nextCursor = nextCursor
    }
}

/// One per Inbox window. A search or sort change supersedes any in-flight page.
@MainActor
@Observable
public final class DiscussionList {
    public private(set) var entries: [Discussion] = []
    public private(set) var total = 0
    public private(set) var unreadThreads = 0
    public private(set) var loading = false
    public private(set) var failed = false
    public var canLoadMore: Bool { nextCursor != nil }

    @ObservationIgnored private weak var owner: SessionCoordinator?
    private var query: DiscussionQuery?
    private var nextCursor: String?
    private var cursors: Set<String> = []
    private var revision = 0

    public init() {}

    public func load(_ query: DiscussionQuery, in session: SessionCoordinator) async {
        if owner !== session || self.query != query { reset() }
        owner = session
        self.query = query
        await fetch(query, after: nil, in: session)
    }

    public func loadMore(in session: SessionCoordinator) async {
        guard owner === session else { reset(); return }
        guard !loading, let query, let nextCursor else { return }
        await fetch(query, after: nextCursor, in: session)
    }

    private func reset() {
        revision += 1
        query = nil
        entries = []
        total = 0
        unreadThreads = 0
        nextCursor = nil
        loading = false
        failed = false
        cursors = []
    }

    private func fetch(_ query: DiscussionQuery, after: String?, in session: SessionCoordinator) async {
        revision += 1
        let request = revision
        let epoch = session.connectionEpoch
        loading = true
        failed = false
        defer { if revision == request { loading = false } }
        do {
            guard session.connection == .online else { throw PortError.notConnected }
            let page = try await session.port.fetchDiscussions(query, after: after)
            guard revision == request, epoch == session.connectionEpoch, !Task.isCancelled else { return }
            if after == nil {
                entries = []
                cursors = []
            }
            var seen = Set(entries.map(\.id))
            entries.append(contentsOf: page.entries.filter { seen.insert($0.id).inserted })
            total = page.total
            unreadThreads = page.unreadThreads
            nextCursor = page.nextCursor.flatMap { !$0.isEmpty && cursors.insert($0).inserted ? $0 : nil }
        } catch {
            guard revision == request, epoch == session.connectionEpoch, !Task.isCancelled else { return }
            failed = true
        }
    }
}
