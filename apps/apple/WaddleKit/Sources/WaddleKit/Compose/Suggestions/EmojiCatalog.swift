/// The reaction picker's emoji, grouped. XEP-0444 reactions are free-form
/// emoji, so this is only a convenient starting set.
public enum EmojiCatalog {
    public struct Group: Hashable, Identifiable, Sendable {
        public var id: String { title }
        public let title: String
        public let emoji: [String]
    }

    public static let common = ["👍", "❤️", "😂", "🎉", "👀", "🙏"]

    public static let groups: [Group] = [
        Group(title: "Smileys", emoji: [
            "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂", "🙂", "🙃", "😉", "😊",
            "😇", "🥰", "😍", "🤩", "😘", "😋", "😛", "😜", "🤪", "🤔", "🤨", "😐",
            "😑", "😶", "🙄", "😏", "😬", "😌", "😴", "🤯", "🥳", "😎", "🤓", "🧐",
            "😕", "😟", "😮", "😲", "😳", "🥺", "😢", "😭", "😱", "😤", "😡", "🤬",
        ]),
        Group(title: "Gestures", emoji: [
            "👍", "👎", "👌", "✌️", "🤞", "🤟", "🤘", "👋", "🙌", "👏", "🙏", "🤝",
            "💪", "👀", "🫡", "🤷", "🤦", "🙋",
        ]),
        Group(title: "Symbols", emoji: [
            "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "🤍", "💔", "💯", "✅", "❌",
            "⚠️", "❓", "❗", "🔥", "✨", "⭐", "🎉", "🎊", "🚀", "💡", "📌", "🐧",
        ]),
        Group(title: "Things", emoji: [
            "☕", "🍕", "🍺", "🍰", "🎂", "🏆", "🎯", "🎮", "📚", "💻", "📷", "🎵",
            "🌈", "☀️", "🌙", "⚡", "🌊", "🌱",
        ]),
    ]

    static let pickerGlyphs = EmojiShortcodes.glyphs.union(common).union(groups.flatMap(\.emoji))
}
