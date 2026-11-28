import Observation

/// Opens a browsed room, rejoining it first if the account left it.
@MainActor
@Observable
public final class BrowseRoomOpening {
    public private(set) var joining: BareJID?
    @ObservationIgnored private var shouldOpenAfterJoin = false

    public init() {}

    public func pageDidDisappear() {
        shouldOpenAfterJoin = false
    }

    /// Returns a destination only while the original open request still applies.
    /// The caller supplies the current navigation state and clears its error before a rejoin.
    public func open(
        _ room: BareJID, using session: SessionCoordinator,
        isStillBrowsing: () -> Bool, willRejoin: () -> Void
    ) async throws -> ConversationID? {
        guard joining == nil, let channel = session.directory.channel(for: room), !channel.isGroupDM else { return nil }
        // The conversation screen joins discovered rooms on demand.
        guard channel.hasLeft else { return channel.conversation }

        joining = room
        shouldOpenAfterJoin = true
        defer { joining = nil }
        willRejoin()
        try await session.rejoinRoom(room)

        guard shouldOpenAfterJoin, isStillBrowsing(),
            let rejoined = session.directory.channel(for: room), !rejoined.hasLeft
        else { return nil }
        return rejoined.conversation
    }
}
