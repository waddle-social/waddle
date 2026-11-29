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
        glyphs = Array(saved.filter { EmojiCatalog.pickerGlyphs.contains($0) && seen.insert($0).inserted }
            .prefix(Self.capacity))
    }

    public func record(_ emoji: String) {
        guard EmojiCatalog.pickerGlyphs.contains(emoji) else { return }
        glyphs = [emoji] + glyphs.lazy.filter { $0 != emoji }.prefix(Self.capacity - 1)
        defaults.set(glyphs, forKey: Self.key)
    }
}
