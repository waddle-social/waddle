import Foundation

/// The accounts as a switcher in the shell offers them: a rail on Mac and
/// iPad (the web's `AccountRail`), a sheet on iPhone (Android's).
public struct AccountSwitcher: Equatable, Sendable {
    public let tiles: [AccountTile]

    public init(tiles: [AccountTile]) {
        self.tiles = tiles
    }

    /// A rail only from two accounts on: one account adds another from its
    /// account menu.
    public var showsRail: Bool { Self.showsRail(accountCount: tiles.count) }

    public static func showsRail(accountCount: Int) -> Bool { accountCount >= 2 }

    /// A tile and the digit that shows it.
    public struct Shortcut: Equatable, Sendable {
        public let number: Int
        public let tile: AccountTile
    }

    /// The first nine accounts, numbered from one.
    public var shortcuts: [Shortcut] {
        zip(1...9, tiles).map { Shortcut(number: $0, tile: $1) }
    }

    public func shortcut(for key: AccountKey) -> Int? {
        shortcuts.first { $0.tile.id == key }?.number
    }
}

extension AccountTile {
    /// The letter on the account's tile: its tenant's first.
    public var initial: String {
        label.first.map { String($0).uppercased() } ?? "?"
    }

    /// The tile read aloud: tenant, address, connection, and what is unread.
    public var spokenSummary: String {
        var parts = [label, jid.description, status.title]
        if unread > 0 { parts.append("\(unread) unread") }
        return parts.joined(separator: ", ")
    }
}
