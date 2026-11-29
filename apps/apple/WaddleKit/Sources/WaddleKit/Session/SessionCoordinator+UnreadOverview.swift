import Foundation

extension SessionCoordinator {
    /// How many sections are fetched at once.
    static var overviewConcurrency: Int { 4 }

    /// Rooms the Activity overview would list right now, without fetching.
    public var unreadOverviewRoomCount: Int {
        overviewCandidates().count
    }

    /// Rebuilds the Activity overview from the current unread state: every
    /// room with an unread room or thread row, newest first, with its
    /// unread messages fetched over XEP-0313 (the room archive, and the
    /// Waddle thread filter for each thread). Sections whose unread state
    /// is unchanged since the last refresh are not refetched.
    public func refreshUnreadOverview() async {
        guard unreadOverview.reloadEpoch == nil else { return }
        let refresh = unreadOverview.begin()
        defer { unreadOverview.end(refresh: refresh) }
        let sections = overviewCandidates().flatMap(Self.sections(of:))
        await loadOverview(refresh, fetching: sections.filter { unreadOverview.cached($0) == nil })
    }

    public func loadUnreadOverviewIfNeeded() async {
        let reloadEpoch = unreadOverview.reloadEpoch
        guard reloadEpoch != connectionEpoch,
              reloadEpoch != nil || !unreadOverview.hasLoaded || unreadOverview.didFail
        else { return }
        await reloadUnreadOverview()
    }

    /// Reloads the inbox and every visible preview, even when counts are unchanged.
    public func reloadUnreadOverview() async {
        guard !Task.isCancelled else { return }
        let epoch = connectionEpoch
        let refresh = unreadOverview.begin(.reload(epoch: epoch))
        // A reload can finish after its Inbox view has been dismissed.
        await Task { await reloadOverview(refresh, epoch: epoch) }.value
    }

    private func reloadOverview(_ refresh: Int, epoch: Int) async {
        defer { unreadOverview.end(refresh: refresh) }
        guard unreadOverview.isCurrent(refresh) else { return }
        guard epoch == connectionEpoch, connection == .online,
              await hydrateInbox(while: { unreadOverview.isCurrent(refresh) }),
              epoch == connectionEpoch
        else {
            unreadOverview.fail(refresh: refresh)
            return
        }
        guard unreadOverview.isCurrent(refresh) else { return }
        await loadOverview(refresh, fetching: overviewCandidates().flatMap(Self.sections(of:)))
    }

    private func loadOverview(_ refresh: Int, fetching sections: [UnreadOverviewSection]) async {
        let epoch = connectionEpoch
        var pending = sections
        var attempted = Set<UnreadOverviewSection>()
        var candidates = overviewCandidates()
        while connection == .online, !pending.isEmpty {
            let results = await fetchOverviewSections(pending)
            guard !Task.isCancelled, unreadOverview.isCurrent(refresh) else { return }
            guard epoch == connectionEpoch else {
                unreadOverview.fail(refresh: refresh)
                return
            }
            for (section, result) in results {
                if case let .success(page) = result {
                    unreadOverview.remember(overviewMessages(in: page, for: section), for: section, refresh: refresh)
                }
            }
            attempted.formUnion(pending)
            // A push can change the needed sections while its archive requests are in flight.
            candidates = overviewCandidates()
            pending = candidates.flatMap(Self.sections(of:)).filter {
                !attempted.contains($0) && unreadOverview.cached($0) == nil
            }
        }
        guard !Task.isCancelled else { return }
        unreadOverview.publish(overviewGroups(candidates), refresh: refresh)
        unreadOverview.finish(refresh: refresh, keeping: candidates.flatMap(Self.sections(of:)))
    }

    /// Marks every room and thread in the overview read.
    public func markOverviewRead() async {
        for candidate in overviewCandidates() {
            if candidate.unread > 0 {
                await markDisplayed(.room(candidate.room))
            }
            for thread in candidate.threads {
                await markThreadRead(thread.key)
            }
        }
    }

    func overviewCandidates() -> [UnreadOverviewCandidate] {
        UnreadOverview.candidates(
            counts: unread.counts,
            threadCounts: unread.threadCounts,
            entry: { [inbox] room, thread in inbox.entry(for: room, threadID: thread) },
            isRoom: { [directory] in directory.isRoom($0) },
            threadTitle: { _, row in UnreadOverview.threadTitle(row) }
        )
    }

    private static func sections(of candidate: UnreadOverviewCandidate) -> [UnreadOverviewSection] {
        var sections: [UnreadOverviewSection] = []
        if candidate.unread > 0 {
            sections.append(UnreadOverviewSection(
                room: candidate.room,
                threadID: nil,
                unread: candidate.unread,
                lastStanzaID: candidate.lastStanzaID
            ))
        }
        for thread in candidate.threads {
            sections.append(UnreadOverviewSection(
                room: candidate.room,
                threadID: thread.key.threadID,
                unread: thread.unread,
                lastStanzaID: thread.lastStanzaID
            ))
        }
        return sections
    }

    private func overviewGroups(_ candidates: [UnreadOverviewCandidate]) -> [UnreadOverviewGroup] {
        candidates.map { candidate in
            let sections = Self.sections(of: candidate)
            let feed = sections.first { $0.threadID == nil }
            let threads = zip(candidate.threads, sections.filter { $0.threadID != nil }).map { thread, section in
                UnreadOverviewThread(
                    key: thread.key,
                    title: thread.title,
                    unread: thread.unread,
                    lastUpdated: thread.lastUpdated,
                    messages: unreadOverview.lastPreview(for: section)
                )
            }
            return UnreadOverviewGroup(
                room: candidate.room,
                title: directory.title(for: .room(candidate.room)),
                unread: candidate.unread,
                mentionsMe: unread.mentions.contains(.room(candidate.room)),
                lastUpdated: candidate.lastUpdated,
                messages: feed.map { unreadOverview.lastPreview(for: $0) } ?? [],
                threads: threads
            )
        }
    }

    private func overviewMessages(in page: ArchivePage, for section: UnreadOverviewSection) -> [TimelineItem] {
        if let threadID = section.threadID {
            return UnreadOverview.threadMessages(
                from: page,
                thread: ThreadKey(room: section.room, threadID: threadID),
                unread: section.unread,
                account: account
            )
        }
        return UnreadOverview.roomMessages(
            from: page,
            room: section.room,
            unread: section.unread,
            readCursor: readCursors.cursor(.room(section.room)),
            account: account
        )
    }

    /// Fetches sections with at most `overviewConcurrency` queries in flight.
    private func fetchOverviewSections(_ sections: [UnreadOverviewSection]) async -> [UnreadOverviewSection: Result<ArchivePage, any Error>] {
        let port = self.port
        return await withTaskGroup(of: (UnreadOverviewSection, Result<ArchivePage, any Error>).self) { group in
            var results: [UnreadOverviewSection: Result<ArchivePage, any Error>] = [:]
            var pending = sections[...]
            var inFlight = 0
            while inFlight < Self.overviewConcurrency, let section = pending.popFirst() {
                group.addTask { await (section, Self.fetch(section, from: port)) }
                inFlight += 1
            }
            while let (section, result) = await group.next() {
                results[section] = result
                if let next = pending.popFirst() {
                    group.addTask { await (next, Self.fetch(next, from: port)) }
                }
            }
            return results
        }
    }

    private nonisolated static func fetch(_ section: UnreadOverviewSection, from port: any XmppPort) async -> Result<ArchivePage, any Error> {
        let max = UnreadOverview.fetchSize(for: section.unread)
        do {
            if let threadID = section.threadID {
                return .success(try await port.fetchThreadHistory(in: section.room, threadID: threadID, before: nil, max: max))
            }
            return .success(try await port.fetchHistory(of: .room(section.room), before: nil, max: max))
        } catch {
            return .failure(error)
        }
    }
}
