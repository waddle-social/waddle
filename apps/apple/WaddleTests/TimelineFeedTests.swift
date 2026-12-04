import Foundation
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class TimelineFeedTests: XCTestCase {
    func testLayoutMatchesReferenceAcrossDayBoundariesAndDST() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Los_Angeles"))
        let midnight = try XCTUnwrap(calendar.date(from: DateComponents(year: 2025, month: 3, day: 7)))
        var dates = (0..<288).map { midnight.addingTimeInterval(TimeInterval($0 * 1_800)) }
        dates.swapAt(47, 48)
        dates.swapAt(142, 145)
        dates[168] = dates[167]
        let items = dates.enumerated().map { index, date in
            row(index, at: date, nick: ["mika", "jo", "priya"][index / 3 % 3], removed: index.isMultiple(of: 11))
        }
        let groupingWindow: TimeInterval = 1_800

        for newestFirst in [false, true] {
            for unreadAnchorID in [nil, items[0].presentationID, items[48].presentationID, items[99].presentationID] {
                let actual = TimelineFeedLayout.entries(
                    for: items, unreadAnchorID: unreadAnchorID, groupingWindow: groupingWindow,
                    newestFirst: newestFirst, calendar: calendar
                )
                let expected = referenceEntries(
                    for: items, unreadAnchorID: unreadAnchorID, groupingWindow: groupingWindow,
                    newestFirst: newestFirst, calendar: calendar
                )
                XCTAssertEqual(actual, expected, "newestFirst=\(newestFirst), unreadAnchorID=\(unreadAnchorID ?? "nil")")
            }
        }
    }

    func testLayoutMatchesReferenceWhenTheClockMovesBackAcrossMidnight() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Goose_Bay"))
        let midnight = try XCTUnwrap(ISO8601DateFormatter().date(from: "1987-10-25T03:00:00Z"))
        let items = [0, 60, 120, 3_600].enumerated().map { index, seconds in
            row(index, at: midnight.addingTimeInterval(TimeInterval(seconds)))
        }
        for newestFirst in [false, true] {
            XCTAssertEqual(
                TimelineFeedLayout.entries(for: items, unreadAnchorID: nil, groupingWindow: 120, newestFirst: newestFirst, calendar: calendar),
                referenceEntries(for: items, unreadAnchorID: nil, groupingWindow: 120, newestFirst: newestFirst, calendar: calendar)
            )
        }
    }

    func testEveryFeedRangeMatchesTheFullFeedInBothOrders() throws {
        let store = TimelineStore()
        store.account = SampleSession.ana
        let start = Date(timeIntervalSince1970: 1_741_334_400)
        var messages: [WireMessage] = (0..<36).map { index in
            let day = index / 12
            let position = index % 12
            let date = start.addingTimeInterval(TimeInterval(day * 86_400 + position * 60))
            let item = row(index, at: date, nick: ["mika", "jo", "priya"][position / 3 % 3])
            var message = item.message
            if position == 0 {
                message.thread = item.id
            } else if position == 6 {
                // The quoted parent is a thread reply outside the visible feed.
                message.reply = .init(id: "layout-\(36 + day)", author: nil, fallback: nil)
            } else if index == 17 {
                message.from = JID(parsing: SampleSession.releaseTrain.description)
                message.thread = "call-chat"
                message.callThread = .init(kind: .room, hasVideo: false)
            }
            return message
        }
        for day in 0..<3 {
            let date = start.addingTimeInterval(TimeInterval(day * 86_400 + 90))
            var reply = row(36 + day, at: date, nick: "jo").message
            reply.thread = "layout-\(day * 12)"
            reply.reply = .init(id: "layout-\(day * 12)", author: nil, fallback: nil)
            messages.append(reply)
        }
        store.ingest(contentsOf: messages)
        let timeline = store.timeline(for: .room(SampleSession.releaseTrain))
        let items = timeline.feedItems
        XCTAssertEqual(items.count, 36)
        XCTAssertEqual(timeline.items.count, 39)
        let anchor = try XCTUnwrap(timeline.item(withID: "layout-14")).presentationID
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(secondsFromGMT: 0))
        let cache = TimelineFeedCache()

        for newestFirst in [false, true] {
            let layout = TimelineFeed.Layout(
                unreadAnchorID: anchor, groupingWindow: 120, newestFirst: newestFirst, calendar: calendar
            )
            let full = TimelineFeed(
                items: items, layout: layout,
                thread: { timeline.threadSummary(for: $0) }, replyParent: { timeline.item(withID: $0) }
            )
            XCTAssertEqual(full.entries.first { $0.item.id == "layout-0" }?.thread?.replyCount, 1)
            XCTAssertEqual(full.entries.first { $0.item.id == "layout-6" }?.replyParent?.id, "layout-36")
            #if os(macOS)
            let call = try XCTUnwrap(full.entries.first { $0.item.callAnchor != nil })
            XCTAssertFalse(full.keyboardRowIDs.contains(call.id))
            #endif

            for lower in 0...items.count {
                for upper in lower...items.count {
                    let range = lower..<upper
                    let expectedItems = Array(items[range])
                    let ids = Set(expectedItems.map(\.presentationID))
                    let feed = cache.feed(for: timeline, range: range, layout: layout)
                    let context = "range=\(range), newestFirst=\(newestFirst)"
                    XCTAssertEqual(feed.entries, full.entries.filter { ids.contains($0.id) }, context)
                    XCTAssertEqual(feed.items, expectedItems, context)
                    XCTAssertEqual(feed.galleryItems, full.galleryItems.filter { ids.contains($0.presentationID) }, context)
                    XCTAssertEqual(feed.newestFirst, newestFirst, context)
                    #if os(macOS)
                    XCTAssertEqual(feed.keyboardRowIDs, full.keyboardRowIDs.filter { ids.contains($0) }, context)
                    #endif
                }
            }
        }
    }

    func testUnreadDividerAtFeedRangeBoundaries() throws {
        let store = TimelineStore()
        store.account = SampleSession.ana
        let start = Date(timeIntervalSince1970: 1_741_334_400)
        store.ingest(contentsOf: (0..<3).map { row($0, at: start.addingTimeInterval(TimeInterval($0 * 60))).message })
        let timeline = store.timeline(for: .room(SampleSession.releaseTrain))
        let anchor = try XCTUnwrap(timeline.item(withID: "layout-1")).presentationID
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(secondsFromGMT: 0))
        let cache = TimelineFeedCache()
        let social = TimelineFeed.Layout(
            unreadAnchorID: anchor, groupingWindow: 120, newestFirst: true, calendar: calendar
        )
        let beforeAnchor = cache.feed(for: timeline, range: 0..<1, layout: social)
        let readRow = try XCTUnwrap(beforeAnchor.entries.first)
        XCTAssertEqual(readRow.item.id, "layout-0")
        XCTAssertEqual(readRow.unreadDivider, .unreadAbove)

        let afterDivider = cache.feed(for: timeline, range: 1..<2, layout: social)
        let unreadRow = try XCTUnwrap(afterDivider.entries.first)
        XCTAssertEqual(unreadRow.id, anchor)
        XCTAssertNil(unreadRow.unreadDivider)
        XCTAssertFalse(unreadRow.startsGroup)

        let chat = TimelineFeed.Layout(
            unreadAnchorID: anchor, groupingWindow: 120, newestFirst: false, calendar: calendar
        )
        let atAnchor = cache.feed(for: timeline, range: 1..<3, layout: chat)
        let chatRow = try XCTUnwrap(atAnchor.entries.first)
        XCTAssertEqual(chatRow.id, anchor)
        XCTAssertEqual(chatRow.unreadDivider, .unreadBelow)
        XCTAssertNil(chatRow.daySeparator)
        XCTAssertTrue(chatRow.startsGroup)
    }

    func testCacheReusesTheFeedUntilAnInputChanges() throws {
        let cache = TimelineFeedCache()
        let store = TimelineStore()
        store.account = SampleSession.ana
        let room = SampleSession.releaseTrain
        let timeline = store.timeline(for: .room(room))
        let first = row(0, at: Date(timeIntervalSince1970: 1_741_334_400))
        let second = row(1, at: first.sentAt.addingTimeInterval(90))
        let third = row(2, at: second.sentAt.addingTimeInterval(90))
        let fourth = row(3, at: third.sentAt.addingTimeInterval(90))
        store.ingest(contentsOf: [first.message, second.message, third.message])
        let initialAnchor = try XCTUnwrap(timeline.item(withID: second.id)?.presentationID)

        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(secondsFromGMT: 0))
        var unreadAnchorID: String?
        var groupingWindow: TimeInterval = 120
        var newestFirst = false
        var range = 0..<2
        func feed(for source: ConversationTimeline) -> TimelineFeed {
            cache.feed(for: source, range: range, layout: TimelineFeed.Layout(
                unreadAnchorID: unreadAnchorID, groupingWindow: groupingWindow, newestFirst: newestFirst, calendar: calendar
            ))
        }

        var last = feed(for: timeline)
        func checkRebuild(for source: ConversationTimeline? = nil) {
            let source = source ?? timeline
            let next = feed(for: source)
            XCTAssertNotEqual(next, last)
            XCTAssertEqual(feed(for: source), next)
            last = next
        }

        XCTAssertEqual(feed(for: timeline), last)
        range = 1..<3
        checkRebuild()
        XCTAssertEqual(last.items.map(\.id), [second.id, third.id])
        store.ingest(fourth.message)
        checkRebuild()
        unreadAnchorID = initialAnchor
        checkRebuild()
        groupingWindow = 60
        checkRebuild()
        newestFirst = true
        checkRebuild()
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Los_Angeles"))
        checkRebuild()
        let timeZone = calendar.timeZone
        calendar = Calendar(identifier: .buddhist)
        calendar.timeZone = timeZone
        checkRebuild()

        let otherStore = TimelineStore()
        otherStore.account = SampleSession.ana
        otherStore.ingest(contentsOf: [first.message, second.message, third.message])
        otherStore.ingest(fourth.message)
        checkRebuild(for: otherStore.timeline(for: .room(room)))
    }

    private func row(_ index: Int, at date: Date, nick: String = "mika", removed: Bool = false) -> TimelineItem {
        let room = SampleSession.releaseTrain
        let id = "layout-\(index)"
        let stanza = StanzaID(id: id, by: room)
        let message = WireMessage(
            source: .archive(mamID: id), type: .groupchat, from: room.with(resource: nick), to: nil,
            identity: MessageIdentity(stanzaID: stanza, stanzaIDs: [stanza]), timestamp: date, body: id
        )
        return TimelineItem(
            id: id, presentationID: id, conversation: .room(room), isMine: false,
            message: message, body: id, tombstone: removed ? .retracted : nil
        )
    }

    private func referenceEntries(
        for items: [TimelineItem], unreadAnchorID: String?, groupingWindow: TimeInterval,
        newestFirst: Bool, calendar: Calendar
    ) -> [TimelineFeedEntry] {
        let ordered: [TimelineItem] = newestFirst ? items.reversed() : items
        let anchorIndex = ordered.firstIndex { $0.presentationID == unreadAnchorID }
        let dividerID = anchorIndex.flatMap { anchor -> String? in
            let index = newestFirst ? anchor + 1 : anchor
            return ordered.indices.contains(index) ? ordered[index].presentationID : nil
        }
        return ordered.enumerated().map { index, item in
            let previous = index == 0 ? nil : ordered[index - 1]
            let sameDay = previous.map { calendar.isDate($0.sentAt, inSameDayAs: item.sentAt) } ?? false
            let separator = sameDay ? nil : calendar.startOfDay(for: item.sentAt)
            let edge: TimelineUnreadDivider.Edge = newestFirst ? .unreadAbove : .unreadBelow
            let divider = item.presentationID == dividerID ? edge : nil
            let grouped = previous.map {
                item.authorKey == $0.authorKey && !item.authorKey.isEmpty
                    && (item.tombstone == nil) == ($0.tombstone == nil)
                    && abs(item.sentAt.timeIntervalSince($0.sentAt)) <= groupingWindow
            } ?? false
            return TimelineFeedEntry(
                item: item, daySeparator: separator, unreadDivider: divider,
                startsGroup: separator != nil || divider != nil || !grouped, thread: nil, replyParent: nil
            )
        }
    }
}
