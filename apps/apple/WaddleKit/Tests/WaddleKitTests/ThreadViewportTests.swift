import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Thread viewport")
struct ThreadViewportTests {
    @Test func olderControlComesBeforeTheRootInSocialOrder() {
        #expect(ThreadPaging.placement(newestFirst: true, hasRootRow: true) == .beforeRoot)
        #expect(ThreadPaging.placement(newestFirst: true, hasRootRow: false) == .end)
        #expect(ThreadPaging.placement(newestFirst: false, hasRootRow: true) == .start)
    }

    @Test func requestsWhenTheVisibleControlBecomesReadyAndOncePerVisit() {
        var paging = ThreadPaging()
        let steps: [(visible: Bool, history: ThreadHistoryStore.State, requests: Bool)] = [
            (false, .ready(hasOlder: true), false),
            (true, .loadingLatest, false),
            (true, .ready(hasOlder: true), true),
            (true, .loadingOlder, false),
            (true, .ready(hasOlder: true), false),
            (false, .ready(hasOlder: true), false),
            (true, .failedOlder, false),
            (true, .ready(hasOlder: false), false),
        ]
        for step in steps {
            let requests = paging.shouldRequestOlder(visible: step.visible, history: step.history)
            #expect(requests == step.requests, "Visible: \(step.visible), history: \(step.history)")
        }
    }

    @Test func canRequestAnotherPageOnReturnToTheControl() {
        var paging = ThreadPaging()
        let first = paging.shouldRequestOlder(visible: true, history: .ready(hasOlder: true))
        let awayWhileLoading = paging.shouldRequestOlder(visible: false, history: .loadingOlder)
        let awayAfterLoading = paging.shouldRequestOlder(visible: false, history: .ready(hasOlder: true))
        let returned = paging.shouldRequestOlder(visible: true, history: .ready(hasOlder: true))
        #expect(first)
        #expect(!awayWhileLoading)
        #expect(!awayAfterLoading)
        #expect(returned)
    }

    @Test func olderPageRestoresTheVisiblePartOfATallRoot() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let root = ThreadViewport.Row(id: "root", top: -150, height: 900, viewportHeight: 600)
        let known = reply("known")
        let update = viewport.update(
            from: .init([known]), to: [reply("older"), known], visibleRows: [root], retainedIDs: ["root"]
        )
        #expect(update == .restore([root]))
        #expect(root.anchorFraction(in: root) == 0.5)
        #expect(viewport.unseenCount == 0)
    }

    @Test func olderPageKeepsTheLatestEdgeWhenTheRootAndRepliesPreviouslyFit() {
        var viewport = ThreadViewport()
        let root = ThreadViewport.Row(id: "root", top: 30, height: 150, viewportHeight: 600)
        let known = reply("known")
        let update = viewport.update(
            from: .init([known]), to: [reply("older"), known], visibleRows: [root], retainedIDs: ["root", "known"],
            olderControlChanged: true
        )

        #expect(update == .latest(animated: false))
        #expect(viewport.unseenCount == 0)
    }

    @Test func aShorterRowKeepsItsSignedTopOffsetAfterPaging() throws {
        let before = ThreadViewport.Row(id: "reply", top: -200, height: 580, viewportHeight: 600)
        let after = ThreadViewport.Row(id: "reply", top: 30, height: 550, viewportHeight: 600)
        let anchor = try #require(before.anchorFraction(in: after))
        #expect(anchor * (after.viewportHeight - after.height) == -200)
    }

    @Test func viewportKeepsASecondAnchorIfTheFirstRowNoLongerAligns() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let first = ThreadViewport.Row(id: "tall", top: -200, height: 630, viewportHeight: 600)
        let second = ThreadViewport.Row(id: "next", top: 430, height: 100, viewportHeight: 600)
        let resized = ThreadViewport.Row(id: "tall", top: 0, height: 600, viewportHeight: 600)
        let replies = [reply(first.id), reply(second.id)]
        let update = viewport.update(
            from: .init(replies), to: [reply("older")] + replies, visibleRows: [second, first],
            retainedIDs: [first.id, second.id]
        )
        #expect(update == .restore([first, second]))
        #expect(first.anchorFraction(in: resized) == nil)
    }

    @Test(arguments: [false, true])
    func firstReplyKeepsTheReaderOnTheRoot(live: Bool) {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let root = ThreadViewport.Row(id: "root", top: -100, height: 1_000, viewportHeight: 600)
        #expect(!viewport.showsJump(hasReplies: false))
        let update = viewport.update(
            from: .init([]), to: [reply("first", live: live)], visibleRows: [root], retainedIDs: ["root"]
        )
        #expect(update == .restore([root]))
        #expect(viewport.showsJump(hasReplies: true))
        #expect(viewport.unseenCount == (live ? 1 : 0))
    }

    @Test func newRepliesOnlyFollowAReaderAlreadyAtTheLatestEdge() {
        var viewport = ThreadViewport()
        let first = reply("first")
        let newer = reply("newer", live: true)
        let row = ThreadViewport.Row(id: "first", top: 30, height: 100, viewportHeight: 400)
        let offscreen = ThreadViewport.Row(id: "offscreen", top: -90, height: 90, viewportHeight: 400)
        let removed = ThreadViewport.Row(id: "removed", top: -20, height: 50, viewportHeight: 400)
        let open = viewport.update(from: .init([]), to: [first], visibleRows: [], retainedIDs: [])
        #expect(open == .latest(animated: false))
        #expect(!viewport.showsJump(hasReplies: true))
        viewport.setAtLatest(false)
        let whileReading = viewport.update(
            from: .init([first]), to: [first, newer], visibleRows: [row, offscreen, removed],
            retainedIDs: ["first", "offscreen"]
        )
        #expect(whileReading == .restore([row]))
        #expect(row.anchorFraction(in: row) == 0.1)
        #expect(viewport.unseenCount == 1)
        viewport.setAtLatest(true)
        #expect(viewport.unseenCount == 0)
        let atLatest = viewport.update(
            from: .init([first]), to: [first, newer], visibleRows: [row], retainedIDs: ["first"]
        )
        #expect(atLatest == .latest(animated: true))
    }

    @Test func aControlChangeCanRestoreWithoutNewRows() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let root = ThreadViewport.Row(id: "root", top: 40, height: 840, viewportHeight: 440)
        let known = reply("known")
        let update = viewport.update(
            from: .init([known]), to: [known], visibleRows: [root], retainedIDs: ["root"], olderControlChanged: true
        )
        #expect(update == .restore([root]))
        #expect(root.anchorFraction(in: root) == -0.1)
    }

    @Test func delayedLiveRepliesCountOnceEvenBetweenTheSameEndpoints() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let first = reply("10:00")
        let last = reply("10:05", live: true)
        let delayed = reply("10:03", live: true)
        let archive = reply("10:04")
        let row = ThreadViewport.Row(id: first.presentationID, top: -20, height: 100, viewportHeight: 600)
        let replies = [first, delayed, archive, last]

        #expect(viewport.update(
            from: .init([first, last]), to: replies, visibleRows: [row], retainedIDs: [row.id]
        ) == .restore([row]))
        #expect(viewport.unseenCount == 1)

        #expect(viewport.update(
            from: .init(replies), to: replies, visibleRows: [row], retainedIDs: [row.id]
        ) == .none)
        #expect(viewport.unseenCount == 1)
    }

    @Test func retractedAndRemovedRepliesStopCountingAsUnseen() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let first = reply("first")
        let removed = reply("removed", live: true)
        let retracted = reply("retracted", live: true)
        let replies = [first, removed, retracted]
        _ = viewport.update(from: .init([first]), to: replies, visibleRows: [], retainedIDs: [])
        #expect(viewport.unseenCount == 2)

        var tombstone = retracted
        tombstone.tombstone = .retracted
        let afterRetraction = [first, removed, tombstone]
        #expect(ThreadViewport.ReplyIDs(replies) != ThreadViewport.ReplyIDs(afterRetraction))
        _ = viewport.update(from: .init(replies), to: afterRetraction, visibleRows: [], retainedIDs: [])
        #expect(viewport.unseenCount == 1)

        let archiveCopy = reply(removed.id, presentationID: "archive-copy")
        let archived = [first, archiveCopy, tombstone]
        _ = viewport.update(from: .init(afterRetraction), to: archived, visibleRows: [], retainedIDs: [])
        #expect(viewport.unseenCount == 1)

        _ = viewport.update(
            from: .init(archived), to: [first, tombstone], visibleRows: [], retainedIDs: [], explicitScroll: true
        )
        #expect(viewport.unseenCount == 0)
    }

    @Test func aLiveCopyOfAnAlreadyVisibleArchivedReplyIsNotUnseen() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let first = reply("first")
        let archived = reply("known")
        let live = reply("known", live: true, presentationID: "live-copy")
        let last = reply("last")

        _ = viewport.update(from: .init([first, archived, last]), to: [first, live, last], visibleRows: [], retainedIDs: [])
        #expect(viewport.unseenCount == 0)
    }

    @Test(arguments: [false, true])
    func revalidatedRepliesAlreadySeenAtLatestDoNotCountAgain(changedPresentationID: Bool) {
        var viewport = ThreadViewport()
        let seen = reply("seen", live: true)
        let root = ThreadViewport.Row(id: "root", top: -150, height: 900, viewportHeight: 600)
        _ = viewport.update(from: .init([]), to: [seen], visibleRows: [], retainedIDs: ["root"])
        viewport.setAtLatest(false)
        _ = viewport.update(from: .init([seen]), to: [], visibleRows: [root], retainedIDs: ["root"])

        let revalidated = reply("seen", live: true, presentationID: changedPresentationID ? "new-copy" : nil)
        let arrival = reply("new", live: true)
        _ = viewport.update(from: .init([]), to: [revalidated, arrival], visibleRows: [root], retainedIDs: ["root"])
        #expect(viewport.unseenCount == 1)
    }

    @Test func aVerifiedAuthoredCopyWithoutASharedStanzaIDIsNotUnseen() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        var archived = reply("known")
        archived.message.identity = .init(originID: "authored")
        archived.message.authorRealJID = bare("jo@example.test")
        var live = reply("room-id", live: true)
        live.message.identity.originID = "authored"
        live.message.authorRealJID = archived.message.authorRealJID
        let merged = ThreadHistory.merged(live: [live], fetched: [archived])
        #expect(merged.map(\.presentationID) == [live.presentationID])

        _ = viewport.update(from: .init([archived]), to: merged, visibleRows: [], retainedIDs: [])
        #expect(viewport.unseenCount == 0)
    }

    @Test func anExplicitScrollTakesPrecedenceOverAnArrival() {
        var viewport = ThreadViewport()
        viewport.setAtLatest(false)
        let root = ThreadViewport.Row(id: "root", top: -150, height: 900, viewportHeight: 600)
        let update = viewport.update(
            from: .init([]), to: [reply("first", live: true)], visibleRows: [root], retainedIDs: ["root"],
            explicitScroll: true
        )
        #expect(update == .none)
    }

    private func reply(_ id: String, live: Bool = false, presentationID: String? = nil) -> TimelineItem {
        var message = roomMessage(id, from: "Jo", stanzaID: id, at: date(0))
        message.source = live ? .live : .archive(mamID: id)
        return TimelineItem(
            id: id, presentationID: presentationID ?? id, conversation: roomConversation, isMine: false,
            message: message, body: id
        )
    }
}
