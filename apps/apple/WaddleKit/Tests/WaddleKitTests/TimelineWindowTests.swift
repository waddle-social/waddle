import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Timeline window")
struct TimelineWindowTests {
    private func index(_ numbers: some Sequence<Int>) -> TimelineFeedIndex {
        index(ids: numbers.map { "row-\($0)" })
    }

    private func index(ids: [String]) -> TimelineFeedIndex {
        let row = TimelineItem(
            id: "wire-id", conversation: roomConversation, isMine: false,
            message: roomMessage("row", from: "bob", stanzaID: "wire-id"), body: "row"
        )
        return TimelineFeedIndex(items: ids.map { row.presented(as: $0) })
    }

    @Test(arguments: [false, true])
    func firstNonemptyPublicationStartsAtTheNewest150(trimming: Bool) {
        var window = TimelineWindow()
        #expect(window.isEmpty)
        #expect(window.resolve(in: index(0..<0), trimming: trimming) == 0..<0)
        #expect(window.resolve(in: index(0..<1_000), trimming: trimming) == 850..<1_000)
        #expect(!window.reachesOldest)
    }

    @Test func resolvesFromTheMinimumPositionOfEverySurvivingRow() {
        var window = TimelineWindow(sizes: .init(size: 4))
        _ = window.resolve(in: index(0..<8))
        let reordered = index([0, 1, 2, 5, 3, 6, 4, 7, 8])

        #expect(window.resolve(in: reordered) == 3..<9)
        #expect(window.resolve(in: index([0, 1, 2, 3, 6, 7, 8])) == 3..<7)
    }

    @Test func prependedHistoryJoinsAWindowThatReachedTheOldestRow() {
        var window = TimelineWindow()
        _ = window.resolve(in: index(0..<150))

        #expect(window.resolve(in: index(-100..<150)) == 0..<250)
        #expect(window.reachesOldest)
    }

    @Test func trimmingNeedsTheFlagAndMoreThan200Rows() {
        var window = TimelineWindow()
        _ = window.resolve(in: index(0..<1_000))

        #expect(window.resolve(in: index(0..<1_049), trimming: true) == 850..<1_049)
        #expect(window.resolve(in: index(0..<1_050), trimming: true) == 850..<1_050)
        #expect(window.resolve(in: index(0..<1_051), trimming: false) == 850..<1_051)
        #expect(window.resolve(in: index(0..<1_052), trimming: true) == 901..<1_052)
    }

    @Test func trimmingKeeps150ThroughThePreviousNewestPlusTheIncomingBatch() {
        var window = TimelineWindow()
        let feed = index(0..<1_000)
        _ = window.resolve(in: feed)
        #expect(window.grow(in: feed) == true)

        #expect(window.resolve(in: index(0..<1_001), trimming: true) == 850..<1_001)
        #expect(window.resolve(in: index(0..<1_002), trimming: true) == 850..<1_002)
        #expect(window.resolve(in: index(0..<1_153), trimming: true) == 852..<1_153)
        #expect(window.resolve(in: index(0..<1_154), trimming: true) == 1_003..<1_154)
    }

    @Test func trimmingKeepsOlderContextIfDeletionsShortenedTheSuffix() {
        var window = TimelineWindow()
        _ = window.resolve(in: index(0..<1_000))
        let afterDeletion = Array(0..<850) + [999]
        #expect(window.resolve(in: index(afterDeletion)) == 850..<851)
        let afterArrival = index(afterDeletion + Array(1_000..<1_201))
        #expect(window.resolve(in: afterArrival, trimming: true) == 701..<1_052)
    }

    @Test func growingAdds150AndClampsAtZero() {
        var window = TimelineWindow()
        let feed = index(0..<425)
        _ = window.resolve(in: feed)

        #expect(window.grow(in: feed) == true)
        #expect(window.range == 125..<425)
        #expect(window.grow(in: feed) == true)
        #expect(window.range == 0..<425)
        #expect(window.grow(in: feed) == false)
        #expect(window.reachesOldest)
    }

    @Test func includingProvidesOlderContextWhetherOrNotTheRowIsAlreadyInTheWindow() {
        var window = TimelineWindow()
        let feed = index(0..<400)
        _ = window.resolve(in: feed)

        #expect(window.include("row-275", in: feed) == true)
        #expect(window.range == 200..<400)
        #expect(window.include("row-380", in: feed) == true)
        #expect(window.range == 200..<400)
        #expect(window.include("row-185", in: feed) == true)
        #expect(window.range == 110..<400)
        #expect(window.include("row-20", in: feed) == true)
        #expect(window.range == 0..<400)
        #expect(window.include("missing", in: feed) == false)
        #expect(window.range == 0..<400)
    }

    @Test func trimToLatestKeepsExactly150WhenAvailable() {
        var window = TimelineWindow()
        let feed = index(0..<400)
        _ = window.resolve(in: feed)
        #expect(window.grow(in: feed) == true)

        window.trimToLatest(in: feed)

        #expect(window.range == 250..<400)
    }

    @Test func emptyAndSmallFeedsAreFullyReachedAndAnEmptyPublicationResetsTheWindow() {
        var window = TimelineWindow()
        let small = index(0..<40)
        #expect(window.resolve(in: small) == 0..<40)
        #expect(!window.isEmpty)
        #expect(window.reachesOldest)
        window.trimToLatest(in: small)
        #expect(window.range == 0..<40)

        let empty = index(0..<0)
        #expect(window.resolve(in: empty) == 0..<0)
        #expect(window.isEmpty)
        #expect(window.reachesOldest)
        #expect(window.grow(in: empty) == false)
        #expect(window.resolve(in: index(0..<250)) == 100..<250)
    }

    @Test(arguments: [false, true])
    func allIdsGoneStartsOverAtTheNewest150(reachedOldest: Bool) {
        var window = TimelineWindow()
        _ = window.resolve(in: index(0..<(reachedOldest ? 100 : 300)))
        #expect(window.reachesOldest == reachedOldest)

        #expect(window.resolve(in: index(1_000..<1_300)) == 150..<300)
    }
}
