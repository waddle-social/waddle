extension SessionCoordinator {
    /// Refreshes the newest replies; the cache stays readable during the request.
    public func loadThreadHistory(_ thread: ThreadKey) async {
        guard !isStopped, !Task.isCancelled, threadHistory.beginLatest(thread) else { return }
        await fetchLatestThreadPage(thread, epoch: connectionEpoch)
    }

    public func loadOlderThreadHistory(_ thread: ThreadKey) async {
        guard !isStopped, !Task.isCancelled, let cursor = threadHistory.beginOlder(thread) else { return }
        let epoch = connectionEpoch
        await fetchThreadPage(thread, before: cursor, epoch: epoch)
        guard epoch == connectionEpoch, threadHistory.beginQueuedLatest(thread) else { return }
        await fetchLatestThreadPage(thread, epoch: epoch)
    }

    private func fetchLatestThreadPage(_ thread: ThreadKey, epoch: Int) async {
        // The cache request belongs to the session even if its screen closes.
        await Task { await fetchThreadPage(thread, before: nil, epoch: epoch) }.value
    }

    private func fetchThreadPage(_ thread: ThreadKey, before cursor: String?, epoch: Int) async {
        guard epoch == connectionEpoch else { return }
        do {
            try Task.checkCancellation()
            guard connection == .online else { throw PortError.notConnected }
            let page = try await port.fetchThreadHistory(
                in: thread.room, threadID: thread.threadID, before: cursor, max: Self.historyPageSize
            )
            try Task.checkCancellation()
            guard epoch == connectionEpoch else { return }
            threadHistory.finish(page, before: cursor, for: thread, account: account)
        } catch ArchiveCursorError.expired {
            guard epoch == connectionEpoch else { return }
            guard let cursor else {
                threadHistory.fail(thread)
                return
            }
            threadHistory.rejectCursor(cursor, for: thread)
            guard !Task.isCancelled, visibleThread == thread, threadHistory.beginLatest(thread) else { return }
            await fetchThreadPage(thread, before: nil, epoch: epoch)
        } catch {
            guard epoch == connectionEpoch else { return }
            threadHistory.fail(thread)
        }
    }
}
