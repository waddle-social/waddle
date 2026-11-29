extension SessionCoordinator {
    /// Refreshes the newest replies; the cache stays readable during the request.
    public func loadThreadHistory(_ thread: ThreadKey) async {
        guard !isStopped, !Task.isCancelled, threadHistory.beginLatest(thread) else { return }
        let epoch = connectionEpoch
        // The cache request belongs to the session even if its screen closes.
        await Task { await fetchThreadPage(thread, before: nil, epoch: epoch) }.value
    }

    public func loadOlderThreadHistory(_ thread: ThreadKey) async {
        guard !isStopped, !Task.isCancelled, let cursor = threadHistory.beginOlder(thread) else { return }
        await fetchThreadPage(thread, before: cursor, epoch: connectionEpoch)
    }

    private func fetchThreadPage(_ thread: ThreadKey, before cursor: String?, epoch: Int) async {
        do {
            guard connection == .online else { throw PortError.notConnected }
            let page = try await port.fetchThreadHistory(
                in: thread.room, threadID: thread.threadID, before: cursor, max: Self.historyPageSize
            )
            try Task.checkCancellation()
            guard epoch == connectionEpoch else { return }
            threadHistory.finish(page, before: cursor, for: thread, account: account)
        } catch ArchiveCursorError.expired where cursor != nil && !Task.isCancelled {
            guard epoch == connectionEpoch else { return }
            threadHistory.restartAfterExpiredCursor(thread)
            await fetchThreadPage(thread, before: nil, epoch: epoch)
        } catch {
            guard epoch == connectionEpoch else { return }
            threadHistory.fail(thread)
        }
    }
}
