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
        recent.record("👍\u{200D}")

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

    @Test func malformedStoredEntriesDoNotCrowdOutValidEmoji() throws {
        let suite = "RecentEmojiStoreTests.\(UUID())"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let invalid = ["", "not an emoji", "1", "1\u{FE0F}", "👍👍", "😀\u{FE0E}", "😀\u{0301}"]
            + (0..<24).map { "invalid \($0)" }
        defaults.set(invalid + ["👍\u{200D}", "👍", "🇳🇴", "👨‍👩‍👧", "1️⃣", "📷", "👍"], forKey: "waddle.apple.recent-emojis")

        #expect(RecentEmojiStore(defaults: defaults).glyphs == ["👍", "🇳🇴", "👨‍👩‍👧", "1️⃣", "📷"])
    }

    @Test func mixedStoredTypesPreserveValidPicksWhenRecordingAgain() throws {
        let suite = "RecentEmojiStoreTests.\(UUID())"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let stored: [Any] = ["👍", true, "🎉", "👍"]
        defaults.set(stored, forKey: "waddle.apple.recent-emojis")

        let recent = RecentEmojiStore(defaults: defaults)
        #expect(recent.glyphs == ["👍", "🎉"])
        recent.record("👀")
        #expect(RecentEmojiStore(defaults: defaults).glyphs == ["👀", "👍", "🎉"])
    }
}
