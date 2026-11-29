import Foundation

public enum EmojiPickerSearch: Hashable, Sendable {
    case browse
    case results([String])

    public init(_ query: String) {
        let query = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard query.unicodeScalars.count >= EmojiShortcodes.minimumQueryLength else {
            self = .browse
            return
        }

        var glyphs: [String] = []
        var seen = Set<String>()
        for shortcode in EmojiShortcodes.matches(query) where seen.insert(shortcode.glyph).inserted {
            glyphs.append(shortcode.glyph)
            if glyphs.count == 60 { break }
        }
        self = .results(glyphs)
    }
}
