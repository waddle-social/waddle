extension SessionCoordinator {
    /// Refreshes the newest replies; a current cache stays readable during the request.
    public func loadThreadHistory(_ thread: ThreadKey) async {
        guard !isStopped, !Task.isCancelled, let request = threadHistory.beginLatest(thread) else { return }
        await fetchLatestThreadPage(thread, request: request)
    }

    public func retryThreadHistory(_ thread: ThreadKey) async {
        if threadHistory.state(for: thread) == .unavailable {
            // The join echo reloads every open thread in this room.
            await ensureJoined(thread.room)
        } else {
            await loadThreadHistory(thread)
        }
    }

    public func loadOlderThreadHistory(_ thread: ThreadKey) async {
        guard !isStopped, !Task.isCancelled, let request = threadHistory.beginOlder(thread) else { return }
        await fetchThreadPage(thread, request: request)
        guard let latest = threadHistory.beginQueuedLatest(thread) else { return }
        await fetchLatestThreadPage(thread, request: latest)
    }

    /// A public room archive can be queried before the join echo. Refresh
    /// those windows now that the stream can observe the room continuously.
    func refreshThreadsAfterJoining(_ room: BareJID) {
        threadHistory.invalidateArchives(in: room)
        let threads = threadHistory.openThreads.filter { $0.room == room }
        guard !threads.isEmpty else { return }
        let observation = threadHistory.roomObservation(in: room)
        Task { [weak self] in
            guard let self else { return }
            for thread in threads {
                guard observation == self.threadHistory.roomObservation(in: room) else { return }
                if self.threadHistory.isOpen(thread) { await self.loadThreadHistory(thread) }
            }
        }
    }

    private func fetchLatestThreadPage(_ thread: ThreadKey, request: ThreadHistoryStore.Request) async {
        // The cache request belongs to the session even if its screen closes.
        await Task { await fetchThreadPage(thread, request: request) }.value
    }

    private func fetchThreadPage(_ thread: ThreadKey, request: ThreadHistoryStore.Request) async {
        do {
            try Task.checkCancellation()
            guard connection == .online else { throw PortError.notConnected }
            let page = try await port.fetchThreadHistory(
                in: thread.room, threadID: thread.threadID, before: request.before, max: Self.historyPageSize
            )
            try Task.checkCancellation()
            threadHistory.finish(page, request: request, for: thread)
        } catch ArchiveCursorError.expired {
            if request.before == nil {
                threadHistory.fail(request, for: thread)
            } else if threadHistory.rejectCursor(request, for: thread), !Task.isCancelled, visibleThread == thread,
                      let latest = threadHistory.beginLatest(thread) {
                await fetchThreadPage(thread, request: latest)
            }
        } catch {
            threadHistory.fail(request, for: thread)
        }
    }
}
