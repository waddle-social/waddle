import Foundation
import Observation

/// A 1:1 conversation in the DM list.
public struct DirectConversation: Hashable, Sendable, Identifiable {
    public var id: BareJID { peer }
    public let peer: BareJID
    public var lastActivity: Date
    public var preview: String?

    public init(peer: BareJID, lastActivity: Date, preview: String?) {
        self.peer = peer
        self.lastActivity = lastActivity
        self.preview = preview
    }

    public var conversation: ConversationID { .direct(peer) }
}

/// Spaces, channels, group DMs, the DM list and per-conversation notify
/// modes.
@MainActor
@Observable
public final class DirectoryStore {
    public private(set) var spaces: [Space] = []
    /// Space channels the account is in, ordered by position then name.
    public private(set) var channels: [Channel] = []
    /// Rooms the account left, which it can rejoin. Never group DMs.
    public private(set) var leftRooms: [Channel] = []
    public private(set) var groupDMs: [Channel] = []
    /// DMs, most recent first.
    public private(set) var directConversations: [DirectConversation] = []
    public private(set) var notifyModes: [ConversationID: NotifyMode] = [:]
    private var showingMessagesInPush: Set<ConversationID> = []
    public private(set) var hasLoadedTopology = false
    /// The account's bookmarks have been read since sign-in, so `leftRooms`
    /// says which rooms it left. Until then no room is known to be left.
    public private(set) var knowsLeftRooms = false

    @ObservationIgnored private var roomJIDs: Set<BareJID> = []
    /// Names the peer of a 1:1.
    @ObservationIgnored public let names: DisplayNameStore

    public init(names: DisplayNameStore = DisplayNameStore()) {
        self.names = names
    }

    public func isRoom(_ jid: BareJID) -> Bool {
        roomJIDs.contains(jid)
    }

    public func channel(for jid: BareJID) -> Channel? {
        channels.first { $0.roomJID == jid } ?? groupDMs.first { $0.roomJID == jid }
            ?? leftRooms.first { $0.roomJID == jid }
    }

    public func hasLeft(_ room: BareJID) -> Bool {
        leftRooms.contains { $0.roomJID == room }
    }

    public func channels(in spaceID: String?) -> [Channel] {
        guard let spaceID else { return channels }
        return channels.filter { $0.spaceID == spaceID }
    }

    public func title(for conversation: ConversationID) -> String {
        switch conversation.kind {
        case .room:
            return channel(for: conversation.jid)?.name ?? conversation.jid.localpart ?? conversation.jid.description
        case .direct:
            return names.name(of: conversation.jid)
        }
    }

    /// The stored mode, or the default for the conversation.
    public func notifyMode(for conversation: ConversationID) -> NotifyMode {
        notifyModes[conversation] ?? defaultNotifyMode(for: conversation)
    }

    /// Every message in a 1:1, group chat or members-only room.
    /// Rooms whose access is open or unknown default to mentions.
    func defaultNotifyMode(for conversation: ConversationID) -> NotifyMode {
        guard conversation.isRoom else { return .always }
        guard let channel = channel(for: conversation.jid) else { return .onMention }
        return channel.isGroupDM || channel.membersOnly == true ? .always : .onMention
    }

    /// Whether push notifications for the conversation show who wrote and
    /// what. Off unless the account turned it on.
    public func showsMessagesInPush(for conversation: ConversationID) -> Bool {
        showingMessagesInPush.contains(conversation)
    }

    public func apply(_ topology: Topology) {
        spaces = topology.spaces
        let previous = Dictionary(
            (channels + groupDMs + leftRooms).map { ($0.roomJID, $0) },
            uniquingKeysWith: { first, _ in first }
        )
        let sorted = topology.channels.map { channel in
            let known = previous[channel.roomJID]
            // Without the account's bookmarks nothing says which rooms it
            // left, so what was known stands.
            let hasLeft = topology.ownBookmarksLoaded ? channel.hasLeft : known?.hasLeft ?? false
            return channel.with(hasLeft: hasLeft)
                .withKnownMembersOnly(channel.membersOnly ?? known?.membersOnly)
                // Discovery could not read the room (it then knows nothing of
                // members-only either): who may pin stays as known. A room it
                // did read decides, even by saying nothing.
                .withPinPermission(channel.pinPermission ?? (channel.membersOnly == nil ? known?.pinPermission : nil))
        }.sorted(by: Self.listOrder)
        groupDMs = sorted.filter(\.isGroupDM)
        channels = sorted.filter { !$0.isGroupDM && !$0.hasLeft }
        var left = sorted.filter { !$0.isGroupDM && $0.hasLeft }
        if !topology.ownBookmarksLoaded {
            // A left room that no space lists is known only from the
            // bookmarks, so this lookup could not have found it.
            let listed = Set(topology.channels.map(\.roomJID))
            left += leftRooms.filter { !listed.contains($0.roomJID) }
            left.sort(by: Self.listOrder)
        }
        leftRooms = left
        roomJIDs = Set(topology.channels.map(\.roomJID)).union(leftRooms.map(\.roomJID))
        hasLoadedTopology = true
        if topology.ownBookmarksLoaded { knowsLeftRooms = true }
    }

    private static func listOrder(_ first: Channel, _ second: Channel) -> Bool {
        (first.position, first.name.lowercased()) < (second.position, second.name.lowercased())
    }

    /// Adds or replaces a room, ordered by position then name.
    public func upsert(_ channel: Channel) {
        roomJIDs.insert(channel.roomJID)
        channels.removeAll { $0.roomJID == channel.roomJID }
        groupDMs.removeAll { $0.roomJID == channel.roomJID }
        leftRooms.removeAll { $0.roomJID == channel.roomJID }
        if channel.isGroupDM {
            groupDMs.append(channel)
            groupDMs.sort(by: Self.listOrder)
        } else if channel.hasLeft {
            leftRooms.append(channel)
            leftRooms.sort(by: Self.listOrder)
        } else {
            channels.append(channel)
            channels.sort(by: Self.listOrder)
        }
    }

    /// Removes a room and its notification preference.
    public func remove(_ room: BareJID) {
        channels.removeAll { $0.roomJID == room }
        groupDMs.removeAll { $0.roomJID == room }
        leftRooms.removeAll { $0.roomJID == room }
        roomJIDs.remove(room)
        notifyModes.removeValue(forKey: .room(room))
        showingMessagesInPush.remove(.room(room))
    }

    /// Records 1:1 activity, moving the peer to the top of the DM list.
    public func touchDirect(_ peer: BareJID, at date: Date, preview: String?) {
        if let index = directConversations.firstIndex(where: { $0.peer == peer }) {
            var existing = directConversations[index]
            guard date >= existing.lastActivity || preview == nil else { return }
            existing.lastActivity = max(existing.lastActivity, date)
            if let preview { existing.preview = preview }
            directConversations.remove(at: index)
            directConversations.insert(existing, at: insertionIndex(for: existing.lastActivity))
        } else {
            let created = DirectConversation(peer: peer, lastActivity: date, preview: preview)
            directConversations.insert(created, at: insertionIndex(for: date))
        }
    }

    public func setNotifyMode(_ mode: NotifyMode, for conversation: ConversationID) {
        notifyModes[conversation] = mode
    }

    /// The mode as the account stores it. A nil mode uses the conversation's default.
    public func setStoredNotifyMode(_ mode: NotifyMode?, for conversation: ConversationID) {
        notifyModes[conversation] = mode
    }

    public func setShowsMessagesInPush(_ shows: Bool, for conversation: ConversationID) {
        if shows {
            showingMessagesInPush.insert(conversation)
        } else {
            showingMessagesInPush.remove(conversation)
        }
    }

    public func replaceNotifySettings(_ settings: NotifySettings) {
        notifyModes = settings.modes
        showingMessagesInPush = settings.showingMessagesInPush
    }

    public func clear() {
        spaces = []
        channels = []
        groupDMs = []
        leftRooms = []
        directConversations = []
        notifyModes = [:]
        showingMessagesInPush = []
        roomJIDs = []
        hasLoadedTopology = false
        knowsLeftRooms = false
    }

    private func insertionIndex(for date: Date) -> Int {
        directConversations.firstIndex { $0.lastActivity < date } ?? directConversations.count
    }
}
