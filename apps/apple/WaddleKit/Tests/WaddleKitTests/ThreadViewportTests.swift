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
        #expect(update == .restore(root))
        #expect(root.anchorFraction == 0.5)
        #expect(viewport.unseenCount == 0)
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
        #expect(update == .restore(root))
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
        #expect(whileReading == .restore(row))
        #expect(row.anchorFraction == 0.1)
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
        #expect(update == .restore(root))
        #expect(root.anchorFraction == -0.1)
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

    private func reply(_ id: String, live: Bool = false) -> TimelineItem {
        var message = roomMessage(id, from: "Jo", stanzaID: id, at: date(0))
        message.source = live ? .live : .archive(mamID: id)
        return TimelineItem(
            id: id, presentationID: id, conversation: roomConversation, isMine: false, message: message, body: id
        )
    }
}
