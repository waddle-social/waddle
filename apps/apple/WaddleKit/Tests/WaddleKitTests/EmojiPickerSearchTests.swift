import Testing
@testable import WaddleKit

struct EmojiPickerSearchTests {
    @Test func trimsAndMatchesShortcodeAliasesWithoutRepeatingGlyphs() {
        #expect(EmojiPickerSearch("  THUMB  ") == .results(["🤔", "👍", "👎", "🫰"]))
    }

    @Test func shortQueriesKeepBrowsingAndUnmatchedQueriesShowEmptyResults() {
        #expect(EmojiPickerSearch(" f ") == .browse)
        #expect(EmojiPickerSearch("zzzzzz") == .results([]))
    }

    @Test func capsBroadQueriesAtSixtyDistinctGlyphs() {
        guard case let .results(glyphs) = EmojiPickerSearch("face") else {
            Issue.record("Expected search results")
            return
        }
        #expect(glyphs.count == 60)
        #expect(Set(glyphs).count == 60)
    }
}
