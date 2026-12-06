extension SessionCoordinator {
    /// The room feed may have the call end fastening even when thread MAM did not return it.
    public func callAnchorCard(for item: TimelineItem, inThread: Bool = true) -> CallAnchorCard? {
        guard item.callAnchor != nil else { return nil }
        let feed = timelines.timeline(for: item.conversation).items
        let announcement = latestCallAnnouncement(for: item, in: feed, includingFetched: inThread)
        guard let anchor = announcement.callAnchor, announcement.tombstone == nil else { return nil }

        let room = item.conversation.jid
        let isCurrent = inThread
            ? calls.groupPresence.matchesCurrentAnnouncement(announcement)
            : (CallAnchorCard.newestAnnouncementID(in: threadHistory.callAnchors(in: room) + feed) ?? item.id) == item.id
        if inThread, !isCurrent, announcement.callEnded == nil {
            return CallAnchorCard.unverified(anchor: anchor, said: announcement.body)
        }
        return CallAnchorCard.make(
            anchor: anchor, said: announcement.body, ended: announcement.callEnded,
            live: isCurrent ? liveCallAnchor(in: room, anchor: anchor, verifiedThread: inThread) : nil, isNewest: isCurrent
        )
    }

    /// Recheck the card after the tap so an old card cannot join a later call.
    public func joinCall(at announcement: TimelineItem, inThread: Bool = true) async {
        guard callAnchorCard(for: announcement, inThread: inThread)?.action == .join else { return }
        let room = announcement.conversation.jid
        if inThread {
            _ = await joinLiveRoomCall(in: room) {
                let feed = self.timelines.timeline(for: announcement.conversation).items
                let current = self.latestCallAnnouncement(for: announcement, in: feed, includingFetched: true)
                return current.callEnded == nil && current.tombstone == nil
                    && self.calls.groupPresence.matchesCurrentAnnouncement(current)
            }
        } else {
            await joinGroupCall(in: room, video: false)
        }
    }

    private func latestCallAnnouncement(
        for item: TimelineItem, in feed: [TimelineItem], includingFetched: Bool
    ) -> TimelineItem {
        func isSameAnnouncement(_ candidate: TimelineItem) -> Bool {
            if let stanzaID = item.roomStanzaID, candidate.roomStanzaID == stanzaID { return true }
            guard candidate.callAnchor != nil else { return false }
            return candidate.id == item.id
                || item.identity.originID.map { $0 == candidate.identity.originID } == true
        }

        let roomCopy = feed.first(where: isSameAnnouncement)
        guard includingFetched else { return roomCopy ?? item }
        let fetched = item.message.thread.flatMap {
            threadHistory.fetchedRoot(of: ThreadKey(room: item.conversation.jid, threadID: $0))
        }
        let versions = [roomCopy, fetched.flatMap { isSameAnnouncement($0) ? $0 : nil }, item].compactMap { $0 }
        return versions.first { $0.tombstone != nil }
            ?? versions.first { $0.callEnded != nil }
            ?? roomCopy ?? item
    }

    private func liveCallAnchor(in room: BareJID, anchor: CallThreadAnchor, verifiedThread: Bool) -> CallAnchorCard.Live? {
        let isOurs = calls.state.isInGroupCall(in: room) || (verifiedThread && calls.groupSlotHolds(room))
        guard isOurs || calls.groupPresence.hasCall(in: room) else { return nil }
        let rows = GroupCallRoster.rows(
            presence: calls.groupPresence.participants[room] ?? [], live: [], speaking: [], own: account.jid,
            displayName: { names.displayName(of: $0) }
        )
        return CallAnchorCard.Live(
            people: rows.isEmpty && isOurs ? ["You"] : rows.map { $0.isSelf ? "You" : $0.name },
            hasVideo: calls.groupPresence.media[room]?.video ?? anchor.hasVideo,
            isOurs: isOurs,
            isBusy: calls.state.isLive || calls.isLineBusy,
            canJoin: canJoinGroupCall(in: room)
        )
    }
}
