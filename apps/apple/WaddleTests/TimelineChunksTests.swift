import Foundation
import XCTest
@testable import Waddle

final class TimelineChunksTests: XCTestCase {
    func testArrivalsFillAndSealTheNewestChunkWithoutChangingItsID() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<8))
        let original = chunks.chunks
        chunks.update(ids(0..<10))
        XCTAssertEqual(chunks.chunks.map(\.id), original.map(\.id))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [ids(0..<5), ids(5..<10)])

        chunks.update(ids(0..<12))
        XCTAssertEqual(Array(chunks.chunks.prefix(2)).map(\.id), original.map(\.id))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [ids(0..<5), ids(5..<10), ids(10..<12)])
    }

    func testOlderRowsFillShortOldestChunkThenBuildBackward() {
        var chunks = TimelineChunks()
        chunks.update(ids(10..<20))
        chunks.update(ids(12..<20))
        let original = chunks.chunks
        chunks.update(ids(4..<20))
        XCTAssertEqual(Array(chunks.chunks.suffix(2)).map(\.id), original.map(\.id))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [ids(4..<5), ids(5..<10), ids(10..<15), ids(15..<20)])
    }

    func testRemovalShrinksItsChunkAndDropsEmptyChunks() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<15))
        let original = chunks.chunks
        chunks.update(["0", "2", "3", "4"] + ids(10..<15))
        XCTAssertEqual(chunks.chunks.map(\.id), original.prefix(1).map(\.id) + original.suffix(1).map(\.id))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [["0", "2", "3", "4"], ids(10..<15)])
    }

    func testTrimAndArrivalInOneUpdateKeepSurvivingChunks() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<17))
        let surviving = chunks.chunks.dropFirst().map(\.id)
        chunks.update(ids(6..<21))
        XCTAssertEqual(chunks.chunks.dropLast().map(\.id), surviving)
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [ids(6..<10), ids(10..<15), ids(15..<20), ids(20..<21)])
    }

    func testInteriorInsertionJoinsRetainedNeighbourWithoutRebuildingOtherChunks() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<15))
        let original = chunks.chunks
        chunks.update(ids(0..<7) + ["new"] + ids(7..<15))
        XCTAssertEqual(chunks.chunks.map(\.id), original.map(\.id))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [
            ids(0..<5), ["5", "6", "new", "7", "8", "9"], ids(10..<15),
        ])
    }

    func testSwapRebuildsOnlyTheChunkWhoseRowsReordered() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<15))
        let original = chunks.chunks
        let reordered = ids(0..<6) + ["7", "6"] + ids(8..<15)
        chunks.update(reordered)
        XCTAssertEqual(chunks.chunks.first?.id, original.first?.id)
        XCTAssertNotEqual(chunks.chunks[1].id, original[1].id)
        XCTAssertEqual(chunks.chunks.last?.id, original.last?.id)
        XCTAssertEqual(chunks.chunks.flatMap(\.rowIDs), reordered)
    }

    func testRowMovingBetweenChunksRebuildsOnlySourceAndDestination() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<15))
        let original = chunks.chunks
        chunks.update(["0", "1"] + ids(3..<8) + ["2"] + ids(8..<15))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [
            ["0", "1", "3", "4"], ["5", "6", "7", "2", "8", "9"], ids(10..<15),
        ])
        XCTAssertNotEqual(chunks.chunks[0].id, original[0].id)
        XCTAssertNotEqual(chunks.chunks[1].id, original[1].id)
        XCTAssertEqual(chunks.chunks[2].id, original[2].id)
    }

    func testIntactChunksKeepTheirIDsWhenTheirOrderChanges() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<15))
        let original = chunks.chunks
        chunks.update(ids(5..<10) + ids(0..<5) + ids(10..<15))
        XCTAssertEqual(chunks.chunks, [original[1], original[0], original[2]])
    }

    func testOverfullChunksDoNotConsumeRowsFromTheEnds() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<10))
        chunks.update(["0", "older insert"] + ids(1..<8) + ["newer insert"] + ids(8..<10))
        let original = chunks.chunks
        chunks.update(["older"] + original.flatMap(\.rowIDs) + ["newer"])
        XCTAssertEqual(Array(chunks.chunks.dropFirst().dropLast()), original)
        XCTAssertEqual(chunks.chunks.first?.rowIDs, ["older"])
        XCTAssertEqual(chunks.chunks.last?.rowIDs, ["newer"])
    }

    func testDuplicateIDsKeepTheirFirstOccurrenceAndDoNotRebuildChunks() {
        var chunks = TimelineChunks()
        chunks.update(["0", "1", "0"] + ids(2..<10))
        XCTAssertEqual(chunks.chunks.map(\.rowIDs), [ids(0..<5), ids(5..<10)])
        let original = chunks.chunks
        chunks.update(ids(0..<6) + ["4"] + ids(6..<10))
        XCTAssertEqual(chunks.chunks, original)
    }

    private func ids(_ range: Range<Int>) -> [String] { range.map { String($0) } }
}
