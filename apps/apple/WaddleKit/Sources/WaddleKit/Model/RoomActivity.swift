import Foundation

/// Inbox activity shared by the room directory and Home.
struct RoomActivity {
    let unread: Int
    let mentions: Int
    let threadReplies: Int
    let isActive: Bool
    let preview: String?
    let lastUpdated: Int64?

    @MainActor
    init(for channel: Channel, latest: InboxEntry?, threadReplies: Int = 0, unread: UnreadStore) {
        self.unread = channel.hasLeft ? 0 : unread.count(for: channel.conversation)
        mentions = channel.hasLeft ? 0 : unread.mentionCount(for: channel.conversation)
        self.threadReplies = channel.hasLeft ? 0 : threadReplies
        isActive = !channel.hasLeft && unread.hasRoomActivity(in: channel.conversation)
        let entry = channel.hasLeft ? nil : latest
        let text = (entry?.preview ?? entry?.threadTitle)?.trimmingCharacters(in: .whitespacesAndNewlines)
        preview = text.flatMap { $0.isEmpty ? nil : $0 }
        lastUpdated = entry?.lastUpdated
    }
}
