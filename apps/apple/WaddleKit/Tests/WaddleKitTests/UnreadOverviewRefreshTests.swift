import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

extension UnreadOverviewTests {
    @Test func sharedArchiveUIDDoesNotCollideInInboxRowsOrGallery() async throws {
        let (coordinator, port) = online()
        let url = try #require(URL(string: "https://waddle.test/photo.png"))
        let messages = [
            ("One", "room-1", "mam-1"),
            ("Two", "room-2", "mam-1"),
            ("Unstamped", nil, "room-1"),
            ("Ambiguous one", nil, "mam-1"),
            ("Ambiguous two", nil, "mam-1"),
        ].enumerated().map { index, row in
            let (body, stanzaID, uid) = row
            var message = unreadArchiveMessage(body, from: "sam", stanzaID: stanzaID ?? "unused", at: TimeInterval(index))
            message.source = .archive(mamID: uid)
            if stanzaID == nil { message.identity = MessageIdentity() }
            message.sharedFiles = [SharedFile(url: url, mediaType: "image/png", disposition: .inline)]
            return message
        }
        port.inbox = [roomRow(unread: messages.count, last: "mam-1", updated: 1)]
        port.historyPages = [unreadArchivePage(messages)]
        await coordinator.reloadUnreadOverview()

        let items = try #require(coordinator.unreadOverview.groups.first?.messages)
        #expect(items.map(\.body) == ["One", "Two", "Unstamped", "Ambiguous one", "Ambiguous two"])
        #expect(Set(items.map(\.presentationID)).count == items.count)
        let second = try #require(items.first { $0.body == "Two" })
        let selected = try #require(MediaGallery.images(in: second, media: MessageMedia(item: second, decision: .allowed)).first?.id)
        let gallery = try #require(MediaGallery(items: coordinator.unreadOverview.galleryItems, selected: selected) { _ in .allowed })
        #expect(gallery.position == 2)
        #expect(gallery.neighbor(.previous) != selected)
        let first = try #require(gallery.images.first?.id)
        #expect(first.source == selected.source)
        #expect(MediaGallery(items: items, selected: first) { _ in .allowed }?.neighbor(.next) == selected)
        #expect(first != selected)

        var refetched = messages
        refetched[1].source = .archive(mamID: "different-uid")
        port.historyPages = [unreadArchivePage(refetched)]
        await coordinator.reloadUnreadOverview()
        #expect(MediaGallery(items: coordinator.unreadOverview.galleryItems, selected: selected) { _ in .allowed }?.position == 2)
    }

    @Test func sameRoomPushKeepsTheOpenGalleryImage() async throws {
        let (coordinator, port) = online()
        coordinator.unreadOverview.setInboxVisible(true, id: UUID())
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
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.id) == ["s1"])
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
        coordinator.unreadOverview.setInboxVisible(true, id: UUID())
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
            let completed = 1..<version
            port.historyPages = [unreadArchivePage((1...version).map {
                unreadArchiveMessage("Message \($0)", from: "bob", stanzaID: "s\($0)", at: TimeInterval($0))
            })]
            port.releaseHistory()
            await eventually { reloadFinished && port.heldHistory.count == 1 }
            #expect(reloadFinished)
            #expect(!coordinator.unreadOverview.isReloading)
            #expect(coordinator.unreadOverview.groups.first?.unread == version - 1)
            #expect(coordinator.unreadOverview.groups.first?.messages.map(\.id) == completed.map { "s\($0)" })
            #expect(port.historyRequests.count == version)
        }

        port.historyPages = [unreadArchivePage((1...3).map {
            unreadArchiveMessage("Message \($0)", from: "bob", stanzaID: "s\($0)", at: TimeInterval($0))
        })]
        port.holdsHistory = false
        port.releaseHistory()
        await reload.value
        await eventually { !coordinator.unreadOverview.isLoading }
        #expect(port.historyRequests.count == 3)
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.id) == ["s1", "s2", "s3"])
    }

    @Test(arguments: [false, true])
    func leavingInboxStopsAutomaticFollowUps(afterFollowUpStarts: Bool) async {
        let (coordinator, port) = online()
        let inboxID = UUID()
        coordinator.unreadOverview.setInboxVisible(true, id: inboxID)
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.holdsHistory = true
        let reload = Task { await coordinator.reloadUnreadOverview() }
        await eventually(timeout: 30) { port.heldHistory.count == 1 }

        coordinator.handle(.inboxPush(roomRow(unread: 2, last: "s2", updated: 2)))
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("First", from: "bob", stanzaID: "s1", at: 1)])]
        if !afterFollowUpStarts {
            coordinator.unreadOverview.setInboxVisible(false, id: inboxID)
        }
        port.releaseHistory()
        await reload.value
        if afterFollowUpStarts {
            await eventually(timeout: 30) { port.heldHistory.count == 1 }
            coordinator.handle(.inboxPush(roomRow(unread: 3, last: "s3", updated: 3)))
            coordinator.unreadOverview.setInboxVisible(false, id: inboxID)
            port.historyPages = [unreadArchivePage([unreadArchiveMessage("Second", from: "bob", stanzaID: "s2", at: 2)])]
        }
        port.holdsHistory = false
        port.releaseHistory()

        #expect(!coordinator.unreadOverview.isLoading)
        #expect(port.historyRequests.count == (afterFollowUpStarts ? 2 : 1))
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.id) == (afterFollowUpStarts ? ["s1"] : nil))
    }

    @Test(arguments: [false, true])
    func lastInboxDepartureCancelsReloadAndReopeningLoads(duringArchiveBatch: Bool) async {
        let (coordinator, port) = online()
        let inboxID = UUID()
        let otherInboxID = UUID()
        coordinator.unreadOverview.setInboxVisible(true, id: inboxID)
        coordinator.unreadOverview.setInboxVisible(true, id: otherInboxID)
        if duringArchiveBatch {
            // A cancelled manual reload must be retried even after an earlier successful load.
            await coordinator.loadUnreadOverviewIfNeeded()
            #expect(coordinator.unreadOverview.hasLoaded)
        }

        let rooms = (1...6).map { bare("room-\($0)@muc.waddle.test") }
        port.topology = Topology(spaces: [], channels: rooms.map { Channel(roomJID: $0, name: $0.description) })
        coordinator.directory.apply(port.topology)
        port.inbox = rooms.map { roomRow($0, unread: 1, last: "s1", updated: 1) }
        port.inboxFetches.isHolding = !duringArchiveBatch
        port.holdsHistory = duringArchiveBatch
        let reload = Task {
            if duringArchiveBatch {
                await coordinator.reloadUnreadOverview()
            } else {
                await coordinator.loadUnreadOverviewIfNeeded()
            }
        }
        let started = duringArchiveBatch ? 4 : 0
        await eventually(timeout: 30) {
            duringArchiveBatch ? port.heldHistory.count == started : port.inboxFetches.count == 1
        }
        #expect(port.historyRequests.count == started)
        #expect(port.inboxFetches.count == (duringArchiveBatch ? 0 : 1))

        coordinator.unreadOverview.setInboxVisible(false, id: otherInboxID)
        #expect(coordinator.unreadOverview.isReloading)
        coordinator.unreadOverview.setInboxVisible(false, id: inboxID)
        #expect(!coordinator.unreadOverview.isLoading)
        port.inboxFetches.isHolding = false
        port.holdsHistory = false
        port.inboxFetches.release()
        port.releaseHistory()
        await reload.value

        #expect(port.historyRequests.count == started)
        #expect(coordinator.unreadOverview.groups.isEmpty)
        #expect(coordinator.unreadOverview.hasLoaded == duringArchiveBatch)
        #expect(coordinator.unread.total == (duringArchiveBatch ? rooms.count : 0))

        if !duringArchiveBatch {
            coordinator.handle(.connected)
            await coordinator.readyTask?.value
            #expect(coordinator.unread.total == rooms.count)
            #expect(port.historyRequests.isEmpty)
        }

        coordinator.unreadOverview.setInboxVisible(true, id: inboxID)
        port.inbox = rooms.map { roomRow($0, unread: 2, last: "s2", updated: 2) }
        await coordinator.loadUnreadOverviewIfNeeded()
        #expect(coordinator.unreadOverview.groups.map(\.unread) == Array(repeating: 2, count: rooms.count))
        #expect(port.historyRequests.count == started + rooms.count)
    }

    @Test(arguments: [false, true])
    func reloadDoesNotRestoreMessagesReadDuringFetch(newMessageArrives: Bool) async {
        let (coordinator, port) = online()
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.holdsHistory = true
        let reload = Task { await coordinator.reloadUnreadOverview() }
        await eventually { port.heldHistory.count == 1 }

        await coordinator.markDisplayed(roomConversation)
        if newMessageArrives {
            coordinator.handle(.inboxPush(roomRow(unread: 1, last: "s2", updated: 2)))
        }
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("Read", from: "bob", stanzaID: "s1", at: 1)])]
        port.holdsHistory = false
        port.releaseHistory()
        await reload.value

        #expect(coordinator.unreadOverview.groups.first?.unread == (newMessageArrives ? 1 : nil))
        #expect(coordinator.unreadOverview.groups.flatMap(\.messages).isEmpty)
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

    @Test func failedHydrateStillRefreshesPreviewsChangedByAPush() async {
        let (coordinator, port) = online()
        coordinator.unreadOverview.setInboxVisible(true, id: UUID())
        port.inbox = [roomRow(unread: 1, last: "s1", updated: 1)]
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("First", from: "bob", stanzaID: "s1", at: 1)])]
        await coordinator.reloadUnreadOverview()

        port.failsInboxFetch = true
        port.inboxFetches.isHolding = true
        let reload = Task { await coordinator.reloadUnreadOverview() }
        await eventually { port.inboxFetches.count == 1 }
        coordinator.handle(.inboxPush(roomRow(unread: 2, last: "s2", updated: 2)))
        await coordinator.refreshUnreadOverview()
        port.historyPages = [unreadArchivePage([
            unreadArchiveMessage("First", from: "bob", stanzaID: "s1", at: 1),
            unreadArchiveMessage("Second", from: "bob", stanzaID: "s2", at: 2),
        ])]
        port.inboxFetches.release()
        await reload.value
        await eventually { !coordinator.unreadOverview.isLoading }

        #expect(coordinator.unreadOverview.didFail)
        #expect(coordinator.unreadOverview.groups.first?.messages.map(\.id) == ["s1", "s2"])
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

    @Test(arguments: ["s1", "s2"])
    func archivedRetractionShowsItsTombstone(latestInboxStanza: String) async {
        let (coordinator, port) = online()
        coordinator.handle(.inboxPush(roomRow(unread: 1, last: latestInboxStanza, updated: 10)))
        var retract = unreadArchiveMessage("", from: "bob", stanzaID: "s2", at: 2)
        retract.retractsID = "s1"
        port.historyPages = [unreadArchivePage([unreadArchiveMessage("removed body", from: "bob", stanzaID: "s1", at: 1), retract])]

        await coordinator.refreshUnreadOverview()

        #expect(coordinator.unreadOverview.groups.first?.messages.first?.tombstone == .retracted)
    }
}
