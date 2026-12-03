import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Timeline window")
struct TimelineWindowTests {
    private let sizes = TimelineWindow.Sizes(size: 6, step: 2, threshold: 1)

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

    @Test func followsByDefaultAndGrowsBeforeDroppingAStep() {
        var window = TimelineWindow(sizes: sizes)
        #expect(window.resolve(in: index(0..<10)) == 4..<10)
        #expect(window.range == 4..<10)
        #expect(window.isFollowingLatest)
        #expect(!window.isHeld)
        #expect(!window.isEmpty)
        #expect(window.reachesLatest)
        #expect(!window.reachesOldest)

        #expect(window.resolve(in: index(0..<11)) == 4..<11)
        #expect(window.resolve(in: index(0..<12)) == 4..<12)
        #expect(window.resolve(in: index(0..<13)) == 6..<13)
        #expect(window.resolve(in: index(0..<14)) == 6..<14)
        #expect(window.resolve(in: index(0..<25)) == 18..<25)
    }

    @Test func protectedEvictionHoldsABoundedWindowUntilProtectionEnds() {
        var window = TimelineWindow(sizes: sizes)
        _ = window.resolve(in: index(0..<10))
        #expect(window.resolve(in: index(0..<12), protecting: ["row-4"]) == 4..<12)
        #expect(!window.isHeld)
        for count in 13...43 {
            #expect(window.resolve(in: index(0..<count), protecting: ["row-4"]) == 4..<12)
            #expect(window.range.count <= 8)
            #expect(window.isHeld)
            #expect(!window.isFollowingLatest)
            #expect(!window.reachesLatest)
        }

        #expect(window.resolve(in: index(0..<43)) == 36..<43)
        #expect(window.isFollowingLatest)
        #expect(!window.isHeld)
        #expect(window.reachesLatest)
    }

    @Test func protectionOutsideTheDroppedRowsDoesNotHold() {
        var window = TimelineWindow(sizes: sizes)
        _ = window.resolve(in: index(0..<10))
        #expect(window.resolve(in: index(0..<13), protecting: ["row-0", "row-9"]) == 6..<13)
        #expect(window.isFollowingLatest)
        #expect(!window.isHeld)
    }

    @Test func aReaderCanMoveWhileHeldWithoutAutomaticallyResuming() {
        var window = TimelineWindow(sizes: sizes)
        _ = window.resolve(in: index(0..<10))
        let feed = index(0..<13)
        _ = window.resolve(in: feed, protecting: ["row-4"])
        #expect(window.isHeld)
        #expect(window.slide(.older, in: feed) == true)
        #expect(window.range == 2..<8)
        #expect(window.resolve(in: index(0..<14)) == 2..<8)
        #expect(!window.isHeld)
        #expect(!window.isFollowingLatest)
    }

    @Test func detachedRowsIncludeInteriorInsertsAndCapAtTheNewerEnd() {
        var window = TimelineWindow(sizes: sizes)
        let feed = index(0..<16)
        #expect(window.center(on: "row-6", in: feed) == true)
        #expect(window.range == 3..<9)
        let interior = [0, 1, 2, 3, 4, 100, 101, 5, 6, 7, 8] + Array(9..<17)
        let expanded = index(interior)
        #expect(window.resolve(in: expanded) == 3..<11)
        #expect(Array(expanded.ids[window.range]) == index([3, 4, 100, 101, 5, 6, 7, 8]).ids)
        let overflowing = index([0, 1, 2, 3, 4, 100, 101, 102, 5, 6, 7, 8] + Array(9..<18))
        #expect(window.resolve(in: overflowing) == 3..<11)
        #expect(overflowing.id(at: window.range.upperBound - 1) == "row-7")
        #expect(!window.isFollowingLatest)
    }

    @Test func detachedWindowReanchorsOnItsNearestSurvivingRows() {
        var window = TimelineWindow(sizes: sizes)
        #expect(window.center(on: "row-6", in: index(0..<14)) == true)
        let missingEnds = index([0, 1, 2, 4, 5, 6, 7, 9, 10, 11, 12, 13])
        #expect(window.resolve(in: missingEnds) == 3..<7)
        #expect(Array(missingEnds.ids[window.range]) == index(4..<8).ids)
        #expect(!window.isFollowingLatest)

        #expect(window.resolve(in: index([0, 1, 2] + Array(9..<16))) == 4..<10)
        #expect(window.isFollowingLatest)
    }

    @Test func detachedWindowKeepsHeldRowsWhenAReorderedAnchorMovesInside() {
        var window = TimelineWindow(sizes: sizes)
        #expect(window.center(on: "row-6", in: index(0..<14)) == true)
        let reordered = index([0, 1, 2, 4, 5, 3, 6, 7, 8, 9, 10, 11, 12, 13])
        #expect(window.resolve(in: reordered) == 3..<9)
        #expect(Array(reordered.ids[window.range]) == index([4, 5, 3, 6, 7, 8]).ids)
    }

    @Test func prependingAnOlderPagePreservesFollowingAndDetachedRows() {
        let initial = index(0..<12)
        let prepended = index(-5..<12)
        var following = TimelineWindow(sizes: sizes)
        var detached = TimelineWindow(sizes: sizes)
        _ = following.resolve(in: initial)
        #expect(detached.center(on: "row-5", in: initial) == true)

        #expect(following.resolve(in: prepended) == 11..<17)
        #expect(following.isFollowingLatest)
        #expect(detached.resolve(in: prepended) == 7..<13)
        #expect(!detached.isFollowingLatest)
    }

    @Test func slidesByStepsAndFollowsWhenItReachesTheLatest() {
        var window = TimelineWindow(sizes: sizes)
        let feed = index(0..<11)
        _ = window.resolve(in: feed)
        #expect(window.slide(.newer, in: feed) == false)
        #expect(window.slide(.older, in: feed) == true)
        #expect(window.range == 3..<9)
        #expect(!window.isFollowingLatest)
        #expect(window.slide(.newer, in: feed) == true)
        #expect(window.range == 5..<11)
        #expect(window.isFollowingLatest)

        #expect(window.center(on: "row-4", in: feed) == true)
        #expect(window.slide(.older, in: feed) == true)
        #expect(window.range == 0..<6)
        #expect(window.reachesOldest)
        #expect(!window.reachesLatest)
        #expect(window.slide(.older, in: feed) == false)
        #expect(window.range == 0..<6)
    }

    @Test func slidingAShortDetachedRangeAddsRowsOnTheRequestedSideOnly() {
        var window = TimelineWindow(sizes: sizes)
        #expect(window.center(on: "row-6", in: index(0..<14)) == true)
        let missing = index([0, 1, 2, 4, 5, 9, 10, 11, 12, 13])
        #expect(window.resolve(in: missing) == 3..<5)
        #expect(window.slide(.older, in: missing) == true)
        #expect(window.range == 1..<5)
        #expect(window.slide(.newer, in: missing) == true)
        #expect(window.range == 1..<7)
    }

    @Test func slidingOlderStaysDetachedEvenIfTheRangeStillReachesTheLatest() {
        var window = TimelineWindow(sizes: sizes)
        #expect(window.center(on: "row-8", in: index(0..<14)) == true)
        let missing = index(0..<8)
        #expect(window.resolve(in: missing) == 5..<8)
        #expect(window.reachesLatest)
        #expect(window.slide(.older, in: missing) == true)
        #expect(window.range == 3..<8)
        #expect(!window.isFollowingLatest)
        #expect(window.resolve(in: index(0..<9)) == 3..<8)
    }

    @Test func centersAndClampsAtBothEndsAndIgnoresMissingIDs() {
        var window = TimelineWindow(sizes: sizes)
        let feed = index(0..<14)
        #expect(window.center(on: "row-7", in: feed) == true)
        #expect(window.range == 4..<10)
        #expect(window.center(on: "row-1", in: feed) == true)
        #expect(window.range == 0..<6)
        #expect(window.reachesOldest)
        #expect(!window.isFollowingLatest)
        #expect(window.center(on: "row-12", in: feed) == true)
        #expect(window.range == 8..<14)
        #expect(window.isFollowingLatest)

        let before = window
        #expect(window.center(on: "missing", in: feed) == false)
        #expect(window == before)
    }

    @Test func jumpingClearsAHoldAndReturnsToTheNewestSize() {
        var window = TimelineWindow(sizes: sizes)
        _ = window.resolve(in: index(0..<10))
        let feed = index(0..<13)
        _ = window.resolve(in: feed, protecting: ["row-4"])
        #expect(window.isHeld)

        window.jumpToLatest(in: feed)
        #expect(window.range == 7..<13)
        #expect(window.isFollowingLatest)
        #expect(window.reachesLatest)
        #expect(!window.isHeld)
    }

    @Test func keepingRowsSlidesOnlyNearAnEndWithMoreRows() {
        var window = TimelineWindow(sizes: sizes)
        let feed = index(0..<14)
        _ = window.resolve(in: feed)
        #expect(window.slideDirection(toKeep: "row-8", in: feed) == .older)
        #expect(window.slideDirection(toKeep: "row-9", in: feed) == nil)
        #expect(window.slideDirection(toKeep: "row-13", in: feed) == nil)
        #expect(window.slideDirection(toKeep: "row-7", in: feed) == nil)
        #expect(window.slideDirection(toKeep: "missing", in: feed) == nil)
        #expect(window.keep("row-8", in: feed) == true)
        #expect(window.range == 6..<12)
        #expect(window.slideDirection(toKeep: "row-11", in: feed) == .newer)
        #expect(window.keep("row-11", in: feed) == true)
        #expect(window.range == 8..<14)
        #expect(window.isFollowingLatest)
        #expect(window.keep("row-13", in: feed) == false)
    }

    @Test func emptyAndSmallFeedsAreFullyReached() {
        var window = TimelineWindow(sizes: sizes)
        #expect(window.resolve(in: index(0..<0)) == 0..<0)
        #expect(window.isEmpty)
        #expect(window.reachesOldest)
        #expect(window.reachesLatest)

        #expect(window.center(on: "row-4", in: index(0..<10)) == true)
        #expect(!window.isFollowingLatest)
        let small = index(0..<6)
        #expect(window.resolve(in: small) == 0..<6)
        #expect(!window.isEmpty)
        #expect(window.reachesOldest)
        #expect(window.reachesLatest)
        #expect(window.slide(.older, in: small) == false)
        #expect(window.slide(.newer, in: small) == false)
    }

    @Test func followingRefillsTowardOlderRowsWhenRowsVanish() {
        var window = TimelineWindow(sizes: sizes)
        _ = window.resolve(in: index(0..<12))
        let feed = index([0, 1, 2, 3, 4, 7, 8, 11])
        #expect(window.resolve(in: feed) == 2..<8)
        #expect(window.isFollowingLatest)
        #expect(feed.id(at: window.range.lowerBound) == "row-2")
    }

    @Test(arguments: ["row", "💬"])
    func standardSizesTreatPresentationIDsAsOpaque(prefix: String) {
        func feed(_ count: Int) -> TimelineFeedIndex {
            index(ids: (0..<count).map { "\(prefix):\(1_000 - $0)" })
        }
        var window = TimelineWindow(sizes: .standard)
        #expect(window.resolve(in: feed(1_000)) == 850..<1_000)
        #expect(window.resolve(in: feed(1_050)) == 850..<1_050)
        let expanded = feed(1_051)
        #expect(window.resolve(in: expanded) == 900..<1_051)
        #expect(window.slideDirection(toKeep: expanded.id(at: 919), in: expanded) == .older)
        #expect(window.slideDirection(toKeep: expanded.id(at: 920), in: expanded) == nil)
        #expect(window.slide(.older, in: expanded) == true)
        #expect(window.range == 850..<1_000)
        #expect(window.slide(.newer, in: expanded) == true)
        #expect(window.slide(.newer, in: expanded) == true)
        #expect(window.range == 901..<1_051)
        #expect(window.isFollowingLatest)
    }

    @Test func standardSizesHoldCentreAndJump() {
        func feed(_ count: Int) -> TimelineFeedIndex { index(0..<count) }
        var window = TimelineWindow(sizes: .standard)
        _ = window.resolve(in: feed(1_000))
        #expect(window.resolve(in: feed(1_050), protecting: ["row-850"]) == 850..<1_050)
        for count in [1_051, 1_200, 2_000] {
            #expect(window.resolve(in: feed(count), protecting: ["row-850"]) == 850..<1_050)
            #expect(window.isHeld)
        }
        #expect(window.resolve(in: feed(2_000)) == 1_800..<2_000)
        #expect(window.isFollowingLatest)

        #expect(window.center(on: "row-500", in: feed(2_000)) == true)
        #expect(window.range == 425..<575)
        #expect(!window.isFollowingLatest)
        #expect(window.resolve(in: feed(2_100)) == 425..<575)
        #expect(window.center(on: "row-10", in: feed(2_100)) == true)
        #expect(window.range == 0..<150)
        #expect(window.center(on: "row-2090", in: feed(2_100)) == true)
        #expect(window.range == 1_950..<2_100)
        #expect(window.isFollowingLatest)

        _ = window.center(on: "row-500", in: feed(2_100))
        window.jumpToLatest(in: feed(2_100))
        #expect(window.range == 1_950..<2_100)
        #expect(window.isFollowingLatest)
    }
}
