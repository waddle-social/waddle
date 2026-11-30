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
        var valid: [String] = []
        for entry in defaults.array(forKey: Self.key) ?? [] {
            guard let emoji = entry as? String, EmojiCatalog.pickerGlyphs.contains(emoji),
                  seen.insert(emoji).inserted else { continue }
            valid.append(emoji)
            if valid.count == Self.capacity { break }
        }
        glyphs = valid
    }

    public func record(_ emoji: String) {
        guard EmojiCatalog.pickerGlyphs.contains(emoji) else { return }
        glyphs = [emoji] + glyphs.lazy.filter { $0 != emoji }.prefix(Self.capacity - 1)
        defaults.set(glyphs, forKey: Self.key)
    }
}
