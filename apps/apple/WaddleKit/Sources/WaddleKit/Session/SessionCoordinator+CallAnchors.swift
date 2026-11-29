extension SessionCoordinator {
    /// The room feed may have the call end fastening even when thread MAM did not return it.
    public func callAnchorCard(for item: TimelineItem) -> CallAnchorCard? {
        guard item.callAnchor != nil else { return nil }
        let feed = timelines.timeline(for: item.conversation).items
        let announcement = feed.first { $0.id == item.id && $0.callAnchor != nil } ?? item
        guard let anchor = announcement.callAnchor, announcement.tombstone == nil else { return nil }

        let room = item.conversation.jid
        let knownAnchors = threadHistory.callAnchors(in: room) + feed
        let newest = CallAnchorCard.newestAnnouncementID(in: knownAnchors) ?? item.id
        return CallAnchorCard.make(
            anchor: anchor, said: announcement.body, ended: announcement.callEnded,
            live: liveCallAnchor(in: room, anchor: anchor), isNewest: item.id == newest
        )
    }

    /// Recheck the card after the tap so an old card cannot join a later call.
    public func joinCall(at announcement: TimelineItem) async {
        guard callAnchorCard(for: announcement)?.action == .join else { return }
        await joinGroupCall(in: announcement.conversation.jid, video: false)
    }

    private func liveCallAnchor(in room: BareJID, anchor: CallThreadAnchor) -> CallAnchorCard.Live? {
        let isOurs = calls.state.isInGroupCall(in: room)
        guard isOurs || calls.groupPresence.hasCall(in: room) else { return nil }
        let rows = GroupCallRoster.rows(
            presence: calls.groupPresence.participants[room] ?? [], live: [], speaking: [], own: account.jid,
            displayName: { names.displayName(of: $0) }
        )
        return CallAnchorCard.Live(
            people: rows.isEmpty && isOurs ? ["You"] : rows.map { $0.isSelf ? "You" : $0.name },
            hasVideo: calls.groupPresence.media[room]?.video ?? anchor.hasVideo,
            isOurs: isOurs,
            isBusy: calls.state.isLive,
            canJoin: canJoinGroupCall(in: room)
        )
    }
}
