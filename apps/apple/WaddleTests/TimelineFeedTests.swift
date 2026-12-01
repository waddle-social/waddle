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

    func testCacheReusesTheFeedUntilAnInputChanges() throws {
        let cache = TimelineFeedCache()
        let store = TimelineStore()
        store.account = SampleSession.ana
        let room = SampleSession.releaseTrain
        let timeline = store.timeline(for: .room(room))
        let first = row(0, at: Date(timeIntervalSince1970: 1_741_334_400))
        let second = row(1, at: first.sentAt.addingTimeInterval(90))
        store.ingest(first.message)
        let initialAnchor = try XCTUnwrap(timeline.feedItems.first?.presentationID)

        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(secondsFromGMT: 0))
        var unreadAnchorID: String?
        var groupingWindow: TimeInterval = 120
        var newestFirst = false
        var builds = 0
        func feed(for source: ConversationTimeline) -> TimelineFeed {
            cache.feed(for: source, layout: TimelineFeed.Layout(
                unreadAnchorID: unreadAnchorID, groupingWindow: groupingWindow, newestFirst: newestFirst, calendar: calendar
            )) {
                builds += 1
                return source.feedItems
            }
        }

        var last = feed(for: timeline)
        XCTAssertEqual(builds, 1)
        func checkRebuild(for source: ConversationTimeline? = nil, expectedBuilds: Int) {
            let source = source ?? timeline
            let next = feed(for: source)
            XCTAssertNotEqual(next, last)
            XCTAssertEqual(feed(for: source), next)
            XCTAssertEqual(builds, expectedBuilds)
            last = next
        }

        XCTAssertEqual(feed(for: timeline), last)
        XCTAssertEqual(builds, 1)
        store.ingest(second.message)
        checkRebuild(expectedBuilds: 2)
        unreadAnchorID = initialAnchor
        checkRebuild(expectedBuilds: 3)
        groupingWindow = 60
        checkRebuild(expectedBuilds: 4)
        newestFirst = true
        checkRebuild(expectedBuilds: 5)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Los_Angeles"))
        checkRebuild(expectedBuilds: 6)
        let timeZone = calendar.timeZone
        calendar = Calendar(identifier: .buddhist)
        calendar.timeZone = timeZone
        checkRebuild(expectedBuilds: 7)

        let otherStore = TimelineStore()
        otherStore.account = SampleSession.ana
        otherStore.ingest(first.message)
        otherStore.ingest(second.message)
        checkRebuild(for: otherStore.timeline(for: .room(room)), expectedBuilds: 8)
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
