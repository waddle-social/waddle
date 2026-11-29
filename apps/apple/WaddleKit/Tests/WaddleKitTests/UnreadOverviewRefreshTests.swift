import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

extension UnreadOverviewTests {
    @Test func sameRoomPushKeepsTheOpenGalleryImage() async throws {
        let (coordinator, port) = online()
        let url = try #require(URL(string: "https://waddle.test/photo.png"))
        var photo = unreadArchiveMessage("An image", from: "bob", stanzaID: "s1", at: 1)
        photo.sharedFiles = [SharedFile(url: url, mediaType: "image/png", disposition: .inline)]
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.historyPages = [unreadArchivePage([photo])]
        await coordinator.reloadUnreadOverview()

        let first = try #require(coordinator.unreadOverview.groups.first?.messages.first)
        let images = MediaGallery.images(in: first, media: MessageMedia(item: first, decision: .allowed))
        let selected = try #require(images.first?.id)
        port.holdsHistory = true
        let reload = Task { await coordinator.reloadUnreadOverview() }
        await eventually { port.heldHistory.count == 1 }
        coordinator.handle(.inboxPush(roomRow(unread: 2, last: "s2", updated: 2)))
        port.historyPages = [unreadArchivePage([photo])]
        port.releaseHistory()
        await reload.value
        await eventually { port.heldHistory.count == 1 }
        #expect(coordinator.unreadOverview.groups.first?.messages.isEmpty == true)
        #expect(MediaGallery(items: coordinator.unreadOverview.galleryItems, selected: selected) { _ in .allowed }?.current.file.url == url)

        port.historyPages = [unreadArchivePage([photo, unreadArchiveMessage("New", from: "bob", stanzaID: "s2", at: 2)])]
        port.holdsHistory = false
        port.releaseHistory()
        await eventually { !coordinator.unreadOverview.isLoading }

        let items = try #require(coordinator.unreadOverview.groups.first?.messages)
        #expect(items.map(\.id) == ["s1", "s2"])
        #expect(MediaGallery(items: coordinator.unreadOverview.galleryItems, selected: selected) { _ in .allowed }?.current.file.url == url)

        coordinator.handle(.inboxPush(roomRow(unread: 1, last: "s3", updated: 3)))
        port.failingHistoryRequests = 1
        await coordinator.refreshUnreadOverview()
        #expect(MediaGallery(items: coordinator.unreadOverview.galleryItems, selected: selected) { _ in .allowed } == nil)
    }

    @Test func reloadPublishesWhileNewPushesKeepChangingItsSection() async {
        let (coordinator, port) = online()
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.holdsHistory = true
        var reloadFinished = false
        let reload = Task {
            await coordinator.reloadUnreadOverview()
            reloadFinished = true
        }
        await eventually { port.heldHistory.count == 1 }

        for version in 2...3 {
            coordinator.handle(.inboxPush(roomRow(unread: version, last: "s\(version)", updated: Int64(version))))
            await coordinator.refreshUnreadOverview()
            await coordinator.refreshUnreadOverview()
            port.releaseHistory()
            await eventually { reloadFinished && port.heldHistory.count == 1 }
            #expect(reloadFinished)
            #expect(!coordinator.unreadOverview.isReloading)
            #expect(coordinator.unreadOverview.groups.first?.unread == version)
            #expect(port.historyRequests.count == version)
        }

        port.holdsHistory = false
        port.releaseHistory()
        await reload.value
        await eventually { !coordinator.unreadOverview.isLoading }
        #expect(port.historyRequests.count == 3)
    }

    @Test func failedPreviewDoesNotReuseAnotherMessageWithTheSameUnreadCount() async {
        let (coordinator, port) = online()
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("already read", from: "bob", stanzaID: "s1", at: 1)])]
        await coordinator.reloadUnreadOverview()

        port.inbox = [roomRow(unread: 1, last: "s2", updated: 2)]
        port.failingHistoryRequests = 1
        await coordinator.reloadUnreadOverview()

        let group = coordinator.unreadOverview.groups.first
        #expect(group?.unread == 1)
        #expect(group?.preview == .unavailable)
        #expect(group?.messages.isEmpty == true)
        #expect(!coordinator.unreadOverview.didFail)
    }

    @Test func failedReloadReconcilesAReadThatFinishedDuringHydrate() async {
        let (coordinator, port) = online()
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("unread", from: "bob", stanzaID: "s1", at: 1)])]
        await coordinator.reloadUnreadOverview()
        #expect(coordinator.unreadOverview.groups.count == 1)

        port.inboxReadResponses.isHolding = true
        let markAll = Task {
            await coordinator.markOverviewRead()
            await coordinator.refreshUnreadOverview()
        }
        await eventually { port.inboxReadResponses.count == 1 }
        port.failsInboxFetch = true
        port.inboxFetches.isHolding = true
        let reload = Task { await coordinator.reloadUnreadOverview() }
        await eventually { port.inboxFetches.count == 1 }
        await coordinator.refreshUnreadOverview()
        port.inboxReadResponses.release()
        await markAll.value

        port.inboxFetches.release()
        await reload.value
        #expect(port.inboxReads == [room])
        #expect(coordinator.unread.count(for: roomConversation) == 0)
        #expect(coordinator.unreadOverview.groups.isEmpty)
        #expect(coordinator.unreadOverview.didFail)
    }

    @Test(arguments: [false, true])
    func obsoleteArchiveBatchDoesNotRefillItsSlots(streamChanges: Bool) async {
        let (coordinator, port) = online()
        let rooms = (1...6).map { bare("room-\($0)@muc.waddle.test") }
        coordinator.directory.apply(Topology(spaces: [], channels: rooms.map {
            Channel(roomJID: $0, name: $0.description)
        }))
        port.inbox = rooms.map { roomRow($0, unread: 1, last: "s1", updated: 1) }
        port.holdsHistory = true
        let older = Task { await coordinator.reloadUnreadOverview() }
        await eventually { port.heldHistory.count == 4 }

        if streamChanges {
            coordinator.connectionEpoch += 1
        } else {
            port.failsInboxFetch = true
            await coordinator.reloadUnreadOverview()
        }
        port.holdsHistory = false
        port.releaseHistory()
        await older.value

        #expect(port.historyRequests.count == 4)
        #expect(!coordinator.unreadOverview.isLoading)
    }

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
