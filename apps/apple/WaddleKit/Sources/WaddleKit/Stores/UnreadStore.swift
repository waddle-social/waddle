import Foundation
import Observation

/// Per-conversation unread badges. Live messages that are not our own and
/// arrive while the conversation is not on screen increment; opening the
/// conversation clears. The server inbox absolute-sets counts, except for
/// the conversation on screen, whose badge the local read path owns.
@MainActor
@Observable
public final class UnreadStore {
    public private(set) var counts: [ConversationID: Int] = [:]
    private var mentionCounts: [ConversationID: Int] = [:]
    private var roomActivity: Set<ConversationID> = []
    /// Conversations with an unread mention of the account.
    public var mentions: Set<ConversationID> { Set(mentionCounts.keys) }
    public private(set) var activeConversation: ConversationID?
    /// Room-thread badges from the server inbox's thread rows. Kept apart
    /// from `counts`: the server counts a thread reply in both the room row
    /// and the thread row, and each is read separately.
    public private(set) var threadCounts: [ThreadKey: Int] = [:]
    // A read can lower a count and then a push can restore it before an
    // archive query returns. Remember reductions independently of totals.
    @ObservationIgnored private var roomReadRevisions: [ConversationID: Int] = [:]
    @ObservationIgnored private var threadReadRevisions: [ThreadKey: Int] = [:]
    /// The thread on screen, whose badge the local read path owns.
    public private(set) var activeThread: ThreadKey?
    /// Rooms the account left. The server still counts their messages for
    /// a member; nothing is counted for them here.
    private var silencedRooms: Set<BareJID> = []

    public init() {}

    /// Replaces the rooms that count nothing, and forgets their counts.
    public func silence(_ rooms: Set<BareJID>) {
        silencedRooms = rooms
        rooms.forEach(clearRoom)
    }

    private func isSilenced(_ conversation: ConversationID) -> Bool {
        conversation.isRoom && silencedRooms.contains(conversation.jid)
    }

    public func count(for conversation: ConversationID) -> Int {
        counts[conversation] ?? 0
    }

    public func mentionCount(for conversation: ConversationID) -> Int {
        mentionCounts[conversation] ?? 0
    }

    public func hasRoomActivity(in conversation: ConversationID) -> Bool {
        roomActivity.contains(conversation)
    }

    public var totalDirect: Int {
        counts.filter { $0.key.kind == .direct }.values.reduce(0, +)
    }

    public var total: Int {
        counts.values.reduce(0, +)
    }

    public func setActive(_ conversation: ConversationID?) {
        activeConversation = conversation
        if let conversation {
            clear(conversation)
        }
    }

    /// Clears the active marker only if it still names `conversation`, so a
    /// late disappear callback cannot clobber the screen that replaced it.
    public func clearActive(ifMatches conversation: ConversationID) {
        if activeConversation == conversation {
            activeConversation = nil
        }
    }

    /// `countUnread` is false for a message the inbox already accounted
    /// for: it marks room activity, and adds neither an unread nor a mention.
    public func liveMessage(in conversation: ConversationID, isMine: Bool, mentionsMe: Bool, countUnread: Bool = true) {
        guard conversation != activeConversation, !isSilenced(conversation) else { return }
        if conversation.isRoom, !roomActivity.contains(conversation) {
            roomActivity.insert(conversation)
        }
        guard !isMine, countUnread else { return }
        counts[conversation, default: 0] += 1
        if mentionsMe {
            mentionCounts[conversation, default: 0] += 1
        }
    }

    public func clear(_ conversation: ConversationID) {
        setCount(0, for: conversation)
        if roomActivity.contains(conversation) { roomActivity.remove(conversation) }
    }

    /// Absolute set from an authoritative source (inbox, read sync), unless
    /// the conversation is on screen. Room activity clears when we read
    /// or leave the room, separately from the server's unread total.
    public func set(_ count: Int, for conversation: ConversationID) {
        guard conversation != activeConversation, !isSilenced(conversation) else { return }
        setCount(count, for: conversation)
    }

    private func setCount(_ count: Int, for conversation: ConversationID) {
        let previous = counts[conversation]
        if conversation.isRoom, count < (previous ?? 0) {
            roomReadRevisions[conversation, default: 0] += 1
        }
        // A subscript write invalidates every sidebar badge, even when
        // opening an already-read room just removes a missing key.
        let next = count > 0 ? count : nil
        if previous != next { counts[conversation] = next }
        if count <= 0, mentionCounts[conversation] != nil { mentionCounts[conversation] = nil }
    }

    func readRevision(for room: BareJID, threadID: String?) -> Int {
        if let threadID {
            return threadReadRevisions[ThreadKey(room: room, threadID: threadID), default: 0]
        }
        return roomReadRevisions[.room(room), default: 0]
    }

    public func threadCount(for thread: ThreadKey) -> Int {
        threadCounts[thread] ?? 0
    }

    public func setActiveThread(_ thread: ThreadKey?) {
        activeThread = thread
        if let thread {
            clearThread(thread)
        }
    }

    public func clearActiveThread(ifMatches thread: ThreadKey) {
        if activeThread == thread {
            activeThread = nil
        }
    }

    /// Absolute set from the server inbox, unless the thread is on screen.
    public func setThread(_ count: Int, for thread: ThreadKey) {
        guard thread != activeThread, !silencedRooms.contains(thread.room) else { return }
        setThreadCount(count, for: thread)
    }

    private func setThreadCount(_ count: Int, for thread: ThreadKey) {
        let previous = threadCounts[thread]
        if count < (previous ?? 0) {
            threadReadRevisions[thread, default: 0] += 1
        }
        let next = count > 0 ? count : nil
        if previous != next { threadCounts[thread] = next }
    }

    public func clearThread(_ thread: ThreadKey) {
        setThreadCount(0, for: thread)
    }

    /// Forgets a room that is gone, with its threads.
    public func clearRoom(_ room: BareJID) {
        clear(.room(room))
        for thread in threadCounts.keys where thread.room == room {
            clearThread(thread)
        }
    }

    public func clearAll() {
        counts.removeAll()
        mentionCounts.removeAll()
        roomActivity.removeAll()
        threadCounts.removeAll()
        roomReadRevisions.removeAll()
        threadReadRevisions.removeAll()
    }
}
