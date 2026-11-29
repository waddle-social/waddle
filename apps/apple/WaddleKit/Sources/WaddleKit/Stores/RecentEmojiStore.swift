import Foundation
import Observation

/// The most recent picker choices across the app's windows on this device.
@MainActor
@Observable
public final class RecentEmojiStore {
    public static let device = RecentEmojiStore()

    private static let key = "waddle.apple.recent-emojis"
    private static let capacity = 24
    @ObservationIgnored private let defaults: UserDefaults
    public private(set) var glyphs: [String]

    public init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        var seen = Set<String>()
        let saved = defaults.stringArray(forKey: Self.key) ?? []
        glyphs = Array(saved.filter { Self.isPickerGlyph($0) && seen.insert($0).inserted }
            .prefix(Self.capacity))
    }

    public func record(_ emoji: String) {
        guard Self.isPickerGlyph(emoji) else { return }
        glyphs = [emoji] + glyphs.lazy.filter { $0 != emoji }.prefix(Self.capacity - 1)
        defaults.set(glyphs, forKey: Self.key)
    }

    private static func isPickerGlyph(_ glyph: String) -> Bool {
        guard CallReactionLedger.isOneEmoji(glyph), let first = glyph.unicodeScalars.first else { return false }
        let suffix = glyph.unicodeScalars.dropFirst()
        // An ASCII emoji base must be a complete keycap. Other glyphs may
        // contain emoji components, an emoji selector, joiners or flag tags.
        if first.isASCII { return suffix.elementsEqual("\u{FE0F}\u{20E3}".unicodeScalars) }
        return suffix.allSatisfy {
            $0.properties.isEmoji || $0.value == 0xFE0F || $0.value == 0x200D || (0xE0020...0xE007F).contains($0.value)
        }
    }
}
