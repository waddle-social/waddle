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

    func testReorderAndInteriorInsertionRebuildAllChunkIDs() {
        var chunks = TimelineChunks()
        chunks.update(ids(0..<10))
        let original = Set(chunks.chunks.map(\.id))
        let reordered = ["1", "0"] + ids(2..<10)
        chunks.update(reordered)
        XCTAssertTrue(original.isDisjoint(with: chunks.chunks.map(\.id)))
        XCTAssertEqual(chunks.chunks.flatMap(\.rowIDs), reordered)

        let beforeInsert = Set(chunks.chunks.map(\.id))
        let inserted = ["1", "new", "0"] + ids(2..<10)
        chunks.update(inserted)
        XCTAssertTrue(beforeInsert.isDisjoint(with: chunks.chunks.map(\.id)))
        XCTAssertEqual(chunks.chunks.flatMap(\.rowIDs), inserted)
    }

    private func ids(_ range: Range<Int>) -> [String] { range.map { String($0) } }
}
