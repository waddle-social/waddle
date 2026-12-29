#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineLiveWindowHostedTests: XCTestCase {
    func testMacUsesLiveRowsByDefault() throws {
        try XCTSkipUnless(UserDefaults.standard.object(forKey: "TimelineLiveRows") == nil, "Local scrolling override")
        XCTAssertTrue(EnvironmentValues().timelineKeepsNewestRowsLive)
    }

    func testOffscreenImageWaitsUntilItsRowIsRevealed() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            let position = 1_950
            let url = PerformanceImageProtocol.file.url.deletingLastPathComponent().appendingPathComponent("later.png")
            var row = room.timeline.feedItem(at: position)
            row.message.sharedFiles = [SharedFile(url: url, mediaType: "image/png", width: 96, height: 64, disposition: .inline)]
            XCTAssertTrue(room.timeline.publishAlone(row, at: position))
            room.rest()
            XCTAssertNil(room.frame(of: row.presentationID))
            XCTAssertNil(room.imageStore.cached(url))
            try room.reveal(position: position)
            XCTAssertTrue(room.settle { room.imageStore.cached(url) != nil })
        }
    }

    func testFixedMediaReleasesItsContentFarFromTheViewportAndRestoresIt() throws {
        var loaded = false
        let content = VStack(spacing: 0) {
            MessageMediaLoadGate(fixedSize: true) { canLoad in
                Color.clear.onChange(of: canLoad, initial: true) { loaded = canLoad }
            }
            .frame(width: 120, height: 120)
            Color.clear.frame(height: 2_000)
        }
        .environment(\.messageMediaLoading, .liveTimeline)
        try HostedSplitShell.withScrollWindow(content) { view, scroll in
            XCTAssertTrue(HostedSplitShell.settleLayout(of: view) { loaded })
            let height = scroll.contentView.documentRect.height
            HostedSplitShell.scrollTimeline(scroll, to: .bottom)
            XCTAssertTrue(HostedSplitShell.settleLayout(of: view) { !loaded })
            XCTAssertEqual(scroll.contentView.documentRect.height, height, accuracy: 1)
            HostedSplitShell.scrollTimeline(scroll, to: .top)
            XCTAssertTrue(HostedSplitShell.settleLayout(of: view) { loaded })
        }
    }

    func testOpensAtNewestAndFillsWithoutShowingThePill() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            let initial = try XCTUnwrap(room.render.states.first { $0.mode == .live && !$0.renderedRange.isEmpty })
            XCTAssertLessThan(initial.renderedRange.count, 120)
            XCTAssertEqual(initial.renderedRange.upperBound, 2_000)
            XCTAssertEqual(room.state?.renderedRange, 1_880..<2_000)
            XCTAssertEqual(room.state?.entryCount, 120)
            XCTAssertTrue(room.newestIsVisible)
            XCTAssertTrue(room.render.states.allSatisfy { !$0.showsJump })
            XCTAssertTrue(room.render.states.filter { !$0.range.isEmpty }.allSatisfy { $0.mode == .live })
        }
    }

    func testArrivalAtLiveEdgeFollowsButAwayFromItCountsWithoutMovingRows() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            room.ingestArrival()
            XCTAssertTrue(room.settle {
                room.state?.range == 1_880..<2_001 && room.state?.mode == .live && room.newestIsVisible
            })
            XCTAssertEqual(room.state?.unseenCount, 0)

            room.scroll(to: .bottom, inset: room.viewportHeight * 2)
            XCTAssertTrue(room.settle { room.state?.isAtLiveEdge == false && room.state?.showsJump == true })
            let before = room.rowFrames
            XCTAssertFalse(room.newestIsVisible)

            publishArrivals(2, in: room)
            XCTAssertTrue(room.settle { room.state?.range.upperBound == 2_003 && room.state?.unseenCount == 2 })
            XCTAssertEqual(room.state?.mode, .live)
            XCTAssertEqual(room.rowFrames.map(\.id), before.map(\.id))
            for frame in before {
                XCTAssertEqual(try XCTUnwrap(room.frame(of: frame.id)).top, frame.top, accuracy: 1)
            }
        }
    }

    func testReturningToLiveEdgeTrimsFiveHundredArrivalsWithoutMovingNewestRow() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, recordsEntries: true) { room in
            room.scroll(to: .bottom, inset: room.viewportHeight * 2)
            XCTAssertTrue(room.settle { room.state?.isAtLiveEdge == false })
            let anchor = try XCTUnwrap(room.rowFrames.first)
            publishArrivals(500, in: room)
            XCTAssertTrue(room.settle { room.state?.renderedRange == 1_880..<2_500 })
            XCTAssertEqual(room.state?.mode, .live)
            XCTAssertEqual(room.state?.unseenCount, 500)
            XCTAssertEqual(try XCTUnwrap(room.frame(of: anchor.id)).top, anchor.top, accuracy: 1)
            XCTAssertLessThanOrEqual(room.rows.entries.count, 150, "Distant arrivals must not all mount while reading history")
            let newest = room.timeline.feedIndex.id(at: 2_499)
            let revision = room.timeline.revision
            // Observe the newest row before the marker is visible. The clip scrolls
            // synchronously, so its offset delta gives the row's position at the edge
            // before SwiftUI can trim, independent of row/marker callback ordering.
            room.scroll(to: .bottom, inset: 20)
            XCTAssertTrue(room.settle { room.state?.range.count == 620 && room.newestIsVisible })
            let before = try XCTUnwrap(room.frame(of: newest))
            let beforeOffset = room.offset
            room.scroll(to: .bottom)
            let direction: CGFloat = room.scrollView.contentView.isFlipped ? 1 : -1
            let topAtEdge = before.top - direction * (room.offset - beforeOffset)
            XCTAssertTrue(room.settle {
                room.state?.mode == .live && room.state?.range == 2_380..<2_500
                    && room.state?.renderedRange == 2_380..<2_500 && room.newestIsVisible
            })
            let after = try XCTUnwrap(room.frame(of: newest))
            XCTAssertEqual(after.top, topAtEdge, accuracy: 1)
            XCTAssertEqual(room.timeline.revision, revision)
        }
    }

    func testReachingTheOlderEndSwitchesAtOldestRenderedRowThenGrows() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            let before = try XCTUnwrap(room.state)
            try switchAtOlderEnd(from: before.renderedRange, in: room)
            XCTAssertEqual(room.state?.range, 1_880..<2_000)
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty)

            try room.grow()
            XCTAssertEqual(room.state?.range, 1_730..<2_000)
            XCTAssertEqual(room.state?.mode, .lazy)
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty)
        }
    }

    func testCanRevealAnArrivalOutsideTheMountedChunks() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, recordsEntries: true) { room in
            room.scroll(to: .bottom, inset: room.viewportHeight * 2)
            XCTAssertTrue(room.settle { room.state?.isAtLiveEdge == false })
            publishArrivals(500, in: room)
            let id = room.timeline.feedIndex.id(at: 2_250)
            XCTAssertTrue(room.settle { room.state?.unseenCount == 500 })
            XCTAssertNil(room.rows.entries[id])
            try room.reveal(position: 2_250)
            XCTAssertNotNil(room.rows.entries[id])
            XCTAssertEqual(room.state?.mode, .live)
        }
    }

    func testPartialFillPausesAndTerminalHistoryStillMakesUnrenderedRowsReachable() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, rowCount: 120, pauseInitialFill: true) { room in
            let before = try XCTUnwrap(room.state)
            XCTAssertEqual(before.mode, .live)
            XCTAssertEqual(before.range, 0..<120)
            XCTAssertGreaterThan(before.renderedRange.lowerBound, 0)
            XCTAssertFalse(before.isAtLiveEdge)

            room.rest()
            XCTAssertEqual(room.state?.renderedRange, before.renderedRange)
            try switchAtOlderEnd(from: before.renderedRange, in: room)
            XCTAssertEqual(room.state?.renderedRange, 0..<120)

            // Even with no server history left, the unloaded part of the live
            // stack must be reachable after handing off.
            // Not the very end: at the exact end of a lazy list this off-screen host leaves
            // rows unbuilt until the list moves again (the same quirk the CI Mac shows at the
            // newest end). A little short of it, the oldest row is on screen.
            room.scroll(to: .top, inset: 150)
            XCTAssertTrue(room.settle { room.frame(of: room.timeline.feedIndex.id(at: 0)) != nil })
            XCTAssertEqual(room.state?.renderedRange, 0..<120)
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty)
        }
    }

    func testRevealWithinRenderedRowsStaysLiveAndFarRevealSwitchesToLazy() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            try room.reveal(position: 1_950)
            XCTAssertEqual(room.state?.mode, .live)

            try room.reveal(position: 1_399)
            XCTAssertEqual(room.state?.mode, .lazy)
            XCTAssertNotNil(room.frame(of: room.timeline.feedIndex.id(at: 1_399)))
        }
    }

    func testRevealOfUnrenderedLoadedRowUsesRevealInsteadOfKeepPlace() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, rowCount: 120, pauseInitialFill: true) { room in
            let state = try XCTUnwrap(room.state)
            XCTAssertEqual(state.mode, .live)
            XCTAssertGreaterThan(state.renderedRange.lowerBound, state.range.lowerBound)
            let position = state.renderedRange.lowerBound - 1
            let firstScroll = room.render.scrolls.count
            try room.reveal(position: position)
            XCTAssertEqual(room.state?.mode, .lazy)
            XCTAssertNotNil(room.frame(of: room.timeline.feedIndex.id(at: position)))
            XCTAssertEqual(Array(room.render.scrolls.dropFirst(firstScroll)), [.reveal(room.timeline.feedIndex.id(at: position))])
        }
    }

    func testJumpFromSixHundredRowsBackReentersLiveWithoutAnArrival() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            try room.reveal(position: 1_399)
            XCTAssertEqual(room.state?.mode, .lazy)
            XCTAssertFalse(room.newestIsVisible)
            let revision = room.timeline.revision
            let jump = try XCTUnwrap(room.render.jump)

            jump()
            room.rest()
            XCTAssertTrue(room.settle {
                room.state?.mode == .live && room.state?.renderedRange == 1_880..<2_000 && room.newestIsVisible
            })
            XCTAssertEqual(room.timeline.revision, revision)
            XCTAssertEqual(room.state?.showsJump, false)
        }
    }

    func testOwnSendFromFarBackReentersLive() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            try room.reveal(position: 1_399)
            XCTAssertEqual(room.state?.mode, .lazy)

            publishArrivals(1, in: room, mine: true)
            room.rest()
            XCTAssertTrue(room.settle {
                room.state?.mode == .live && room.state?.renderedRange == 1_881..<2_001 && room.newestIsVisible
            })
        }
    }

    func testOwnSendAtLiveEdgeInAGrownLazyWindowReentersLive() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            try switchAtOlderEnd(from: 1_880..<2_000, in: room)
            try room.grow()
            room.returnToLiveEdge()
            XCTAssertEqual(room.state?.mode, .lazy)

            publishArrivals(1, in: room, mine: true)
            room.rest()
            XCTAssertTrue(room.settle {
                room.state?.mode == .live && room.state?.renderedRange == 1_881..<2_001 && room.newestIsVisible
            })
        }
    }

    func testBurstDoesNotReenterLiveUntilTheWindowQualifies() throws {
        try withTimelineHostedRoom(keepsRowsLive: true) { room in
            try switchAtOlderEnd(from: 1_880..<2_000, in: room)
            try room.grow()
            room.returnToLiveEdge()
            XCTAssertEqual(room.state?.mode, .lazy)

            publishArrivals(60, in: room)
            room.rest()
            XCTAssertTrue(room.settle { room.state?.range == 1_880..<2_060 && room.newestIsVisible })
            XCTAssertEqual(room.state?.mode, .lazy)

            publishArrivals(1, in: room)
            room.rest()
            XCTAssertTrue(room.settle {
                room.state?.mode == .live && room.state?.renderedRange == 1_940..<2_061 && room.newestIsVisible
            }, "After the qualifying arrival: mode \(String(describing: room.state?.mode)), window \(String(describing: room.state?.range)), rendered \(String(describing: room.state?.renderedRange)), at live edge \(String(describing: room.state?.isAtLiveEdge)), pending \(String(describing: room.state?.isScrollPending)), pinned \(String(describing: room.state?.isPinnedAtLiveEdge)), newest on screen \(room.newestIsVisible), offset \(room.offset) of document \(room.scrollView.documentView?.frame.height ?? -1) | MODEL \(TimelineWindowModel.debugLatest?.debugState ?? "nil") | window visible \(String(describing: room.scrollView.window?.isVisible)) occlusion \(String(describing: room.scrollView.window?.occlusionState.rawValue)) frame \(String(describing: room.scrollView.window?.frame)) viewport \(room.viewportHeight)")
        }
    }

    func testShortRoomStaysLiveAcrossThreeOwnSendsWithoutRoundTrips() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, rowCount: 1) { room in
            let first = room.render.states.count
            for count in 2...4 {
                publishArrivals(1, in: room, mine: true)
                XCTAssertTrue(room.settle { room.state?.range == 0..<count && room.newestIsVisible })
                XCTAssertEqual(room.state?.mode, .live)
                XCTAssertEqual(room.rowFrames.count, count)
                let firstRow = try XCTUnwrap(room.rowFrames.first)
                let lastRow = try XCTUnwrap(room.rowFrames.last)
                XCTAssertGreaterThanOrEqual(firstRow.top, -1)
                XCTAssertLessThanOrEqual(lastRow.top + lastRow.height, lastRow.viewportHeight + 1)
            }
            XCTAssertTrue(room.render.states.dropFirst(first).allSatisfy { $0.mode == .live })
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty)
        }
    }

    func testMeasuredChunkAcceptsWiderProposalWhenCallPaneCloses() throws {
        let sample = SampleSession()
        sample.seedGeneral()
        let conversation = ConversationID.room(SampleSession.general)
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: nil)
        let entries = TimelineFeedLayout.entries(
            for: sample.coordinator.timelines.timeline(for: conversation).feedItems,
            unreadAnchorID: nil, groupingWindow: Theme.groupingWindow
        )
        XCTAssertEqual(entries.count, TimelineChunks.size)
        let split = CGSize(width: 560, height: 720)
        let chunk = TimelineLiveChunk(entries: entries, width: split.width, typeSize: .large)
        let host = NSHostingController(rootView: sample.host(chunk).environment(actions))
        host.view.setFrameSize(split)
        XCTAssertTrue(HostedSplitShell.settleLayout(of: host.view) { true })

        // During dismissal the parent proposes a wider size before the scroll
        // view reports its new width. Exercise that pass without timing a spring.
        let expanded = CGSize(width: 960, height: split.height)
        XCTAssertEqual(host.sizeThatFits(in: expanded).width, expanded.width, accuracy: 0.5)
    }

    func testPinnedChunkReflowsWhenOneRowGrowsWithoutPublication() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, growingRowPosition: 1_964) { room in
            try room.reveal(position: 1_964)
            XCTAssertEqual(room.state?.mode, .live)
            let growing = room.timeline.feedIndex.id(at: 1_964)
            // This row is in a later full chunk, so it proves both the growing
            // chunk and the following chunk adopted the new layout.
            let below = room.timeline.feedIndex.id(at: 1_965)
            let original = try XCTUnwrap(room.frame(of: growing))
            let originalBelow = try XCTUnwrap(room.frame(of: below))
            let revision = room.timeline.revision
            let extra: CGFloat = 24

            room.rows.growRow(by: extra)
            XCTAssertTrue(room.settle {
                guard let grown = room.frame(of: growing), let next = room.frame(of: below) else { return false }
                return abs(grown.height - original.height - extra) < 1
                    && abs(next.top - grown.top - (originalBelow.top - original.top) - extra) < 1
            })
            XCTAssertEqual(room.timeline.revision, revision)
            let grown = try XCTUnwrap(room.frame(of: growing))
            let nowBelow = try XCTUnwrap(room.frame(of: below))
            XCTAssertEqual(nowBelow.top - grown.top, originalBelow.top - original.top + extra, accuracy: 1)
            for (above, below) in zip(room.rowFrames, room.rowFrames.dropFirst()) {
                XCTAssertLessThanOrEqual(above.top + above.height, below.top + 1)
            }
        }
    }

    /// Accepted in the design: a late message that sorts in above a scrolled-up reader moves
    /// their rows down by its height in live mode. The lazy stack sometimes holds them and
    /// sometimes moves them the same way. It takes an out-of-order delivery or a gap filled
    /// after a reconnect, while scrolled up inside the newest window. Holding the row back
    /// instead would hide a message the reader may have scrolled up to find.
    func testLateInteriorInsertionMovesALiveReaderByItsHeight() throws {
        let lazy = try lateInsertionDisplacement(keepsRowsLive: false)
        let live = try lateInsertionDisplacement(keepsRowsLive: true, insertion: lazy.insertion)
        let height = try XCTUnwrap(live.insertedHeight)
        XCTAssertEqual(live.displacement, height, accuracy: 1)
        // The lazy stack is not held to a figure: it was seen to hold the reader, to move them
        // by the row's height, and to move them by more, depending on which rows it had built.
        XCTAssertGreaterThanOrEqual(lazy.displacement, -1, "The lazy list moved the reader up")
        XCTAssertLessThanOrEqual(lazy.displacement, 100, "The lazy list moved the reader further than seen before (90.5 pt)")
    }

    func testDisappearingRowCannotEraseItsReplacementsRecordedEntry() {
        let probe = TimelineRowProbe()
        probe.recordsEntries = true
        let jid = SampleSession.releaseTrain
        let message = SampleSession.performanceLiveMessage(in: jid, index: 0, body: "A message.")
        let item = TimelineItem(
            id: "row", presentationID: "row", conversation: .room(jid), isMine: false,
            message: message, body: "A message."
        )
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
        )
        let original = UUID()
        let replacement = UUID()
        probe.recordEntry(entry, id: entry.id, owner: original)
        probe.recordEntry(entry, id: entry.id, owner: replacement)

        probe.recordEntry(nil, id: entry.id, owner: original)
        XCTAssertEqual(probe.entries[entry.id], entry)
        probe.recordEntry(nil, id: entry.id, owner: replacement)
        XCTAssertNil(probe.entries[entry.id])
    }

    func testOffscreenLiveRowReceivesEditsReactionsAndTombstones() throws {
        try withTimelineHostedRoom(keepsRowsLive: true, recordsEntries: true) { room in
            let position = 1_950
            let id = room.timeline.feedIndex.id(at: position)
            let original = room.timeline.feedItem(at: position)
            XCTAssertNotNil(room.rows.entries[id], "The off-screen row has already been built")
            var edited = original
            edited.body = "The revised update."
            edited.isEdited = true
            var reacted = edited
            reacted.reactions = [ReactionGroup(emoji: "👍", count: 1, includesMine: false, reactors: ["bob"])]
            var removed = reacted
            removed.tombstone = .retracted

            for replacement in [edited, reacted, removed] {
                // Settled, not sampled: the probe hears that a row left the screen a layout later.
                XCTAssertTrue(room.settle { room.frame(of: id) == nil }, "The row is still on screen at the live edge")
                XCTAssertTrue(room.timeline.publishAlone(replacement, at: position))
                XCTAssertTrue(room.settle {
                    room.state?.revision == room.timeline.revision && room.rows.entries[id]?.item == replacement
                        && room.frame(of: id) == nil
                }, "revision \(String(describing: room.state?.revision)) of \(room.timeline.revision), entry current \(room.rows.entries[id]?.item == replacement), frame \(String(describing: room.frame(of: id))), mode \(String(describing: room.state?.mode)), rendered \(String(describing: room.state?.renderedRange)), pending \(String(describing: room.state?.isScrollPending)), at edge \(String(describing: room.state?.isAtLiveEdge))")
            }
            // Revealed once, at the end. After a reveal SwiftUI was seen to bring the row back to
            // the centre when it next changed size, although this host had scrolled away, so
            // revealing between the changes left the row on screen for the next one.
            try room.reveal(position: position)
            XCTAssertEqual(room.rows.entries[id]?.item, room.timeline.feedItem(at: position))
            XCTAssertEqual(room.state?.mode, .live)
        }
    }

    private func switchAtOlderEnd(from rendered: Range<Int>, in room: TimelineHostedRoom) throws {
        let oldest = room.timeline.feedIndex.id(at: rendered.lowerBound)
        let scrollView = room.scrollView
        room.scroll(to: .top)
        XCTAssertTrue(room.settle { room.state?.mode == .lazy && room.frame(of: oldest) != nil })
        XCTAssertEqual(try XCTUnwrap(room.frame(of: oldest)).top, 0, accuracy: 1)
        XCTAssertTrue(HostedSplitShell.timelineScrollView(in: room.content) === scrollView)
    }

    private func lateInsertionDisplacement(
        keepsRowsLive: Bool, insertion requestedInsertion: Int? = nil
    ) throws -> (displacement: CGFloat, insertion: Int, insertedHeight: CGFloat?) {
        var result: (displacement: CGFloat, insertion: Int, insertedHeight: CGFloat?)?
        try withTimelineHostedRoom(keepsRowsLive: keepsRowsLive) { room in
            let position = 1_966
            let target = room.timeline.feedIndex.id(at: position)
            try room.reveal(position: position)
            XCTAssertEqual(room.state?.mode, keepsRowsLive ? .live : .lazy)
            XCTAssertFalse(room.newestIsVisible)
            let before = try XCTUnwrap(room.frame(of: target))
            let firstVisible = try XCTUnwrap(
                room.rowFrames.compactMap { room.timeline.feedIndex.position(of: $0.id) }.min()
            )
            // The insertion is above the readable viewport, but inside the window.
            // Use the same timestamp and chronological position in both hosts.
            let insertion = requestedInsertion ?? (firstVisible - 2)
            XCTAssertLessThan(insertion, firstVisible)
            XCTAssertGreaterThan(insertion, try XCTUnwrap(room.state).renderedRange.lowerBound)
            let preceding = room.timeline.feedItem(at: insertion - 1)
            let timestamp = preceding.sentAt.addingTimeInterval(1)
            var late = arrival(in: room, id: "interior-arrival", timestamp: timestamp)
            // Preserve the surrounding author groups to isolate the inserted row's height.
            late.message.from = preceding.from
            late.message.authorRealJID = preceding.message.authorRealJID
            var rows = room.timeline.items
            rows.insert(late, at: insertion)
            room.timeline.publish(rows)
            XCTAssertTrue(room.settle { room.state?.revision == room.timeline.revision && room.frame(of: target) != nil })
            XCTAssertEqual(room.state?.mode, keepsRowsLive ? .live : .lazy)
            let displacement = try XCTUnwrap(room.frame(of: target)).top - before.top
            var insertedHeight: CGFloat?
            if keepsRowsLive {
                // Measure the actual inserted row in the same list after capturing the displacement.
                try room.reveal(position: insertion)
                XCTAssertEqual(room.state?.mode, .live)
                insertedHeight = try XCTUnwrap(room.frame(of: late.presentationID)).height
            }
            result = (displacement, insertion, insertedHeight)
        }
        return try XCTUnwrap(result)
    }

    private func publishArrivals(_ count: Int, in room: TimelineHostedRoom, mine: Bool = false) {
        let start = room.timeline.feedIndex.count
        let arrivals = (start..<(start + count)).map { arrival(in: room, id: "live-test-\($0)", mine: mine) }
        room.timeline.publish(room.timeline.items + arrivals)
    }

    private func arrival(in room: TimelineHostedRoom, id: String, mine: Bool = false, timestamp: Date? = nil) -> TimelineItem {
        let jid = room.timeline.conversation.jid
        let stanza = StanzaID(id: id, by: jid)
        let message = WireMessage(
            source: .live, type: .groupchat, from: jid.with(resource: mine ? SampleSession.ana.nick : "mika"),
            to: SampleSession.ana.jid.with(resource: "mac"),
            identity: MessageIdentity(messageID: id, originID: id, stanzaID: stanza, stanzaIDs: [stanza]),
            timestamp: timestamp, body: "A new message."
        )
        return TimelineItem(
            id: id, presentationID: id, conversation: room.timeline.conversation, isMine: mine,
            message: message, body: "A new message.", isLocalEcho: mine
        )
    }
}
#endif
