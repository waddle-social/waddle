import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

extension UnreadOverviewTests {
    @Test func failedHydrateDiffersFromSuccessfulEmptyAndCanBeRetried() async {
        let (coordinator, port) = online()
        port.failsInboxFetch = true
        await coordinator.reloadUnreadOverview()
        #expect(coordinator.unreadOverview.groups.isEmpty)
        #expect(coordinator.unreadOverview.didFail)
        #expect(!coordinator.unreadOverview.isLoading)
        await coordinator.refreshUnreadOverview()
        #expect(coordinator.unreadOverview.didFail)

        port.failsInboxFetch = false
        await coordinator.reloadUnreadOverview()
        #expect(coordinator.unreadOverview.groups.isEmpty)
        #expect(coordinator.unreadOverview.hasLoaded)
        #expect(!coordinator.unreadOverview.didFail)
    }

    @Test func reloadRetainsCachedRowsOnFailureAndRefetchesOnRetry() async {
        let (coordinator, port) = online()
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 10)]
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("cached", from: "bob", stanzaID: "s1", at: 1)])]
        await coordinator.reloadUnreadOverview()

        port.failsInboxFetch = true
        await coordinator.reloadUnreadOverview()
        #expect(coordinator.unreadOverview.didFail)
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.body) == ["cached"])
        #expect(port.historyRequests.count == 1)

        port.failsInboxFetch = false
        port.failingHistoryRequests = 1
        await coordinator.reloadUnreadOverview()
        #expect(!coordinator.unreadOverview.didFail)
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.body) == ["cached"])

        port.historyPages = [unreadArchivePage([unreadArchiveMessage("current", from: "bob", stanzaID: "s1", at: 1)])]
        await coordinator.reloadUnreadOverview()
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.body) == ["current"])
        #expect(port.historyRequests.count == 3)
    }

    @Test func newerReloadSupersedesAnOlderHydrate() async {
        let (coordinator, port) = online()
        port.inbox = [roomRow(unread: 2, last: "old", updated: 10)]
        port.inboxFetches.isHolding = true
        let older = Task { await coordinator.reloadUnreadOverview() }
        await eventually { port.inboxFetches.count == 1 }
        await coordinator.refreshUnreadOverview()
        #expect(coordinator.unreadOverview.isLoading)

        port.inboxFetches.isHolding = false
        port.inbox = []
        await coordinator.reloadUnreadOverview()
        port.inboxFetches.release()
        await older.value

        #expect(coordinator.unreadOverview.groups.isEmpty)
        #expect(coordinator.unread.count(for: roomConversation) == 0)
        #expect(!coordinator.unreadOverview.didFail)
        #expect(!coordinator.unreadOverview.isLoading)
    }

    @Test func aNewStreamCanLoadBeforeTheOldStreamAnswers() async {
        let (coordinator, port) = online()
        port.inboxFetches.isHolding = true
        let older = Task { await coordinator.loadUnreadOverviewIfNeeded() }
        await eventually { port.inboxFetches.count == 1 }
        older.cancel()

        coordinator.connectionEpoch += 1
        port.inboxFetches.isHolding = false
        await coordinator.loadUnreadOverviewIfNeeded()
        #expect(coordinator.unreadOverview.hasLoaded)
        #expect(!coordinator.unreadOverview.isLoading)

        port.inboxFetches.release()
        await older.value
        #expect(!coordinator.unreadOverview.didFail)
    }

    @Test func archivedRetractionShowsItsTombstone() async {
        let (coordinator, port) = online()
        coordinator.handle(.inboxPush(roomRow(unread: 1, last: "s2", updated: 10)))
        var retract = unreadArchiveMessage("", from: "bob", stanzaID: "s2", at: 2)
        retract.retractsID = "s1"
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("removed body", from: "bob", stanzaID: "s1", at: 1), retract])]

        await coordinator.refreshUnreadOverview()

        #expect(coordinator.unreadOverview.groups.first?.messages.first?.tombstone == .retracted)
    }
}
