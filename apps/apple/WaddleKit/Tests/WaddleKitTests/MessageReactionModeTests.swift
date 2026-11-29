import Testing
import WaddleKit

@Suite("Message reaction mode")
struct MessageReactionModeTests {
    private let rows = ["oldest", "middle", "newest"]

    @Test func startsAtTheNewestEligibleMessageAndMovesWithoutWrapping() {
        var mode = MessageReactionMode()
        mode.begin(at: nil)
        #expect(mode.selectedID == nil)
        mode.begin(at: "newest")
        #expect(mode.handle(.down, rows: rows) == .handled)
        #expect(mode.selectedID == "newest")
        #expect(mode.handle(.up, rows: rows) == .handled)
        #expect(mode.selectedID == "middle")
        mode.begin(at: "newest")
        #expect(mode.selectedID == "middle")
        #expect(mode.handle(.up, rows: rows) == .handled)
        #expect(mode.handle(.up, rows: rows) == .handled)
        #expect(mode.selectedID == "oldest")
        #expect(mode.handle(.down, rows: rows) == .handled)
        #expect(mode.selectedID == "middle")
    }

    @Test(arguments: [(1, "👍"), (2, "❤️"), (3, "😂"), (4, "🎉"), (5, "👀")])
    func numberTogglesImmediatelyAndExits(_ choice: (Int, String)) {
        var mode = MessageReactionMode()
        mode.begin(at: "newest")
        #expect(mode.handle(.number(6), rows: rows) == .ignored)
        #expect(mode.selectedID == "newest")
        #expect(mode.handle(.number(choice.0), rows: rows) == .toggle(choice.1))
        #expect(mode.selectedID == nil)
        #expect(mode.handle(.number(choice.0), rows: rows) == .ignored)
    }

    @Test(arguments: [MessageReactionMode.Key.escape, .delete])
    func cancelLeavesTheModeWithoutApplying(_ key: MessageReactionMode.Key) {
        var mode = MessageReactionMode()
        #expect(mode.handle(key, rows: rows) == .ignored)
        mode.begin(at: "newest")
        #expect(mode.handle(key, rows: rows) == .handled)
        #expect(mode.selectedID == nil)
    }

    @Test func changingRowsPreservesSelectionOrFallsBackToNewest() {
        var mode = MessageReactionMode()
        mode.begin(at: "middle")
        mode.update(rows: rows, newestID: "newest")
        #expect(mode.selectedID == "middle")
        #expect(mode.handle(.number(1), rows: ["oldest", "newest"]) == .ignored)
        mode.update(rows: ["oldest", "newest"], newestID: "newest")
        #expect(mode.selectedID == "newest")
        mode.update(rows: [], newestID: nil)
        #expect(mode.selectedID == nil)
        mode.update(rows: rows, newestID: "newest")
        #expect(mode.selectedID == nil)
    }
}
