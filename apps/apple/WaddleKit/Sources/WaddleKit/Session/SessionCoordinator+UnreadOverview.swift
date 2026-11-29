import Foundation

private struct UnreadOverviewRefreshKey: Hashable {
    let sections: Set<UnreadOverviewSection>
    let isOnline: Bool
}

extension SessionCoordinator {
    /// How many sections are fetched at once.
    static var overviewConcurrency: Int { 4 }

    /// Rooms the Activity overview would list right now, without fetching.
    public var unreadOverviewRoomCount: Int {
        overviewCandidates().count
    }

    /// Changes when discovery or inbox pushes change which previews can be fetched.
    public var unreadOverviewRefreshKey: some Hashable {
        UnreadOverviewRefreshKey(
            sections: Set(overviewCandidates().flatMap(Self.sections(of:))),
            isOnline: connection == .online
        )
    }

    /// Rebuilds the Activity overview from the current unread state: every
    /// room with an unread room or thread row, newest first, with its
    /// unread messages fetched over XEP-0313 (the room archive, and the
    /// Waddle thread filter for each thread). Sections whose unread state
    /// is unchanged since the last refresh are not refetched.
    public func refreshUnreadOverview() async {
        let epoch = connectionEpoch
        guard !Task.isCancelled, !unreadOverview.queueUpdate(ifBusyIn: epoch) else { return }
        await startOverviewRequest(.update(epoch: epoch)).value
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
        await startOverviewRequest(.reload(epoch: connectionEpoch)).value
    }

    private func startOverviewRequest(_ request: UnreadOverviewStore.Request) -> Task<Void, Never> {
        let refresh = unreadOverview.begin(request)
        // The Inbox view's debounce task may be replaced while a batch is running.
        let task = Task { await loadOverview(refresh, request: request) }
        unreadOverview.track(task)
        return task
    }

    private func loadOverview(_ refresh: Int, request: UnreadOverviewStore.Request) async {
        let epoch = request.epoch
        let ownsRequest = { !Task.isCancelled && self.connectionEpoch == epoch && self.unreadOverview.isCurrent(refresh) }
        defer {
            if unreadOverview.end(refresh: refresh, continuing: epoch == connectionEpoch) {
                _ = startOverviewRequest(.update(epoch: epoch))
            }
        }
        guard ownsRequest() else { return }
        if request.isReload {
            let hydrated = connection == .online ? await hydrateInbox(while: ownsRequest) : false
            guard ownsRequest() else { return }
            if !hydrated {
                unreadOverview.publish(overviewGroups(overviewCandidates()), refresh: refresh)
                unreadOverview.fail(refresh: refresh)
                return
            }
        }

        let initial = overviewCandidates().flatMap(Self.sections(of:))
        let missing = request.isReload ? initial : initial.filter { unreadOverview.cached($0) == nil }
        var results: [UnreadOverviewSection: Result<ArchivePage, any Error>] = [:]
        if connection == .online, !missing.isEmpty {
            results = await fetchOverviewSections(missing, while: { ownsRequest() && self.connection == .online })
            guard ownsRequest() else { return }
        }

        let candidates = overviewCandidates()
        let current = candidates.flatMap(Self.sections(of:))
        for section in current {
            if case let .success(page)? = results[section] {
                unreadOverview.remember(overviewMessages(in: page, for: section), for: section, refresh: refresh)
            }
        }
        let attempted = Set(initial)
        let awaiting = connection == .online ? current.filter { !attempted.contains($0) && unreadOverview.cached($0) == nil } : []
        unreadOverview.publish(overviewGroups(candidates), awaiting: awaiting, refresh: refresh)
        unreadOverview.finish(refresh: refresh, keeping: current)
        // Publish this batch before asking for any newer versions. An unchanged
        // failed section waits for the next explicit update or reload.
        if !awaiting.isEmpty {
            _ = unreadOverview.queueUpdate(ifBusyIn: epoch)
        }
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
                    messages: unreadOverview.cached(section) ?? []
                )
            }
            return UnreadOverviewGroup(
                room: candidate.room,
                title: directory.title(for: .room(candidate.room)),
                unread: candidate.unread,
                mentionsMe: unread.mentions.contains(.room(candidate.room)),
                lastUpdated: candidate.lastUpdated,
                messages: feed.flatMap { unreadOverview.cached($0) } ?? [],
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
    private func fetchOverviewSections(
        _ sections: [UnreadOverviewSection], while ownsRequest: @escaping @MainActor @Sendable () -> Bool
    ) async -> [UnreadOverviewSection: Result<ArchivePage, any Error>] {
        let port = self.port
        return await withTaskGroup(of: (UnreadOverviewSection, Result<ArchivePage, any Error>)?.self) { group in
            var results: [UnreadOverviewSection: Result<ArchivePage, any Error>] = [:]
            var pending = sections[...]
            func enqueue() {
                guard let section = pending.popFirst() else { return }
                group.addTask {
                    guard await ownsRequest(), !Task.isCancelled else { return nil }
                    return await (section, Self.fetch(section, from: port))
                }
            }
            for _ in 0..<Self.overviewConcurrency where ownsRequest() { enqueue() }
            while let answer = await group.next() {
                guard ownsRequest(), let (section, result) = answer else {
                    group.cancelAll()
                    return [:]
                }
                results[section] = result
                enqueue()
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
