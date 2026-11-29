import Foundation
import Testing
@testable import WaddleKit

@MainActor
struct RecentEmojiStoreTests {
    @Test func pickingAnExistingEmojiMovesItToTheFrontAndPersistsAcrossInstances() throws {
        let suite = "RecentEmojiStoreTests.\(UUID())"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let recent = RecentEmojiStore(defaults: defaults)

        #expect(recent.glyphs.isEmpty)
        recent.record("👍")
        recent.record("👀")
        recent.record("👍")

        #expect(recent.glyphs == ["👍", "👀"])
        #expect(RecentEmojiStore(defaults: defaults).glyphs == ["👍", "👀"])
    }

    @Test func keepsOnlyTheTwentyFourMostRecentPicks() throws {
        let suite = "RecentEmojiStoreTests.\(UUID())"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let recent = RecentEmojiStore(defaults: defaults)
        let picks = "😀😃😄😁😆😅🤣😂🙂🙃😉😊😇🥰😍🤩😘😋😛😜🤪🤔🤨😐😑😶".map(String.init)

        for emoji in picks { recent.record(emoji) }

        #expect(recent.glyphs == Array(picks.suffix(24).reversed()))
        #expect(RecentEmojiStore(defaults: defaults).glyphs == recent.glyphs)
    }
}
