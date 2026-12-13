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
            sections: Set(overviewCandidates().flatMap(sections(of:))),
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
        guard !Task.isCancelled, !unreadOverview.isBusy(in: epoch) else { return }
        await startOverviewRequest(.update(epoch: epoch)).value
    }

    public func loadUnreadOverviewIfNeeded() async {
        let reloadEpoch = unreadOverview.reloadEpoch
        guard reloadEpoch != connectionEpoch,
              reloadEpoch != nil || unreadOverview.needsReload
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
        var shouldFollowUp = false
        defer {
            if unreadOverview.isCurrent(refresh) {
                unreadOverview.end(refresh: refresh)
                if shouldFollowUp, unreadOverview.hasVisibleInbox {
                    _ = startOverviewRequest(.followUp(epoch: epoch))
                }
            }
        }
        guard ownsRequest() else { return }
        if request.isReload {
            let beforeHydrate = overviewCandidates().flatMap(sections(of:))
            let hydrated = connection == .online ? await hydrateInbox(while: ownsRequest) : false
            guard ownsRequest() else { return }
            if !hydrated {
                let candidates = overviewCandidates()
                unreadOverview.publish(overviewGroups(candidates), refresh: refresh)
                unreadOverview.fail(refresh: refresh)
                shouldFollowUp = needsOverviewFollowUp(candidates.flatMap(sections(of:)), after: beforeHydrate)
                return
            }
        }

        let initial = overviewCandidates().flatMap(sections(of:))
        let missing = request.isReload ? initial : initial.filter { unreadOverview.preview(for: $0) == nil }
        if connection == .online, !missing.isEmpty {
            let results = await fetchOverviewSections(missing, while: { ownsRequest() && self.connection == .online })
            guard ownsRequest() else { return }
            for (section, result) in results {
                if case let .success(page) = result {
                    unreadOverview.remember(
                        UnreadOverview.messages(from: page, for: section, account: account), for: section, refresh: refresh
                    )
                }
            }
        }

        let candidates = overviewCandidates()
        let current = candidates.flatMap(sections(of:))
        let completed = Dictionary(uniqueKeysWithValues: initial.map { ($0.id, $0) })
        unreadOverview.publish(overviewGroups(candidates, completed: completed), refresh: refresh)
        unreadOverview.finish(refresh: refresh, keeping: current)
        shouldFollowUp = needsOverviewFollowUp(current, after: initial)
    }

    private func needsOverviewFollowUp(_ current: [UnreadOverviewSection], after initial: [UnreadOverviewSection]) -> Bool {
        let attempted = Set(initial)
        // An unchanged failed section waits for the next explicit update or reload.
        return connection == .online && current.contains {
            !attempted.contains($0) && unreadOverview.preview(for: $0) == nil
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

    /// Includes read revisions as well as counts and stanza IDs so a read
    /// followed by another arrival cannot be mistaken for unchanged state.
    func unreadSections(in room: BareJID) -> Set<UnreadOverviewSection> {
        guard let candidate = overviewCandidates().first(where: { $0.room == room }) else { return [] }
        return Set(sections(of: candidate))
    }

    private func sections(of candidate: UnreadOverviewCandidate) -> [UnreadOverviewSection] {
        var sections: [UnreadOverviewSection] = []
        if candidate.unread > 0 {
            sections.append(UnreadOverviewSection(
                room: candidate.room,
                threadID: nil,
                unread: candidate.unread,
                lastStanzaID: candidate.lastStanzaID,
                readRevision: unread.readRevision(for: candidate.room, threadID: nil),
                readCursor: readCursors.cursor(.room(candidate.room))
            ))
        }
        for thread in candidate.threads {
            sections.append(UnreadOverviewSection(
                room: candidate.room,
                threadID: thread.key.threadID,
                unread: thread.unread,
                lastStanzaID: thread.lastStanzaID,
                readRevision: unread.readRevision(for: candidate.room, threadID: thread.key.threadID),
                readCursor: nil
            ))
        }
        return sections
    }

    private func overviewGroups(
        _ candidates: [UnreadOverviewCandidate],
        completed: [UnreadOverviewSection.ID: UnreadOverviewSection] = [:]
    ) -> [UnreadOverviewGroup] {
        candidates.map { candidate in
            let sections = sections(of: candidate)
            let feed = sections.first { $0.threadID == nil }.flatMap {
                unreadOverview.preview(for: $0, completed: completed[$0.id])
            }
            let threads = zip(candidate.threads, sections.filter { $0.threadID != nil }).map { thread, section in
                let preview = unreadOverview.preview(for: section, completed: completed[section.id])
                return UnreadOverviewThread(
                    key: thread.key,
                    title: thread.title,
                    unread: preview?.section.unread ?? thread.unread,
                    lastUpdated: thread.lastUpdated,
                    messages: preview?.messages ?? []
                )
            }
            return UnreadOverviewGroup(
                room: candidate.room,
                title: directory.title(for: .room(candidate.room)),
                unread: feed?.section.unread ?? candidate.unread,
                mentionsMe: unread.mentions.contains(.room(candidate.room)),
                lastUpdated: candidate.lastUpdated,
                messages: feed?.messages ?? [],
                threads: threads
            )
        }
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
