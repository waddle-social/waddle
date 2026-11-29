/// The keyboard cursor in one feed or thread. Row IDs are in visual order.
public struct MessageFocus: Sendable {
    public enum Direction: Sendable {
        case up, down
    }

    public private(set) var id: String?
    private var rows: [String] = []
    private var newestFirst = false

    public init() {}

    public mutating func update(rows: [String], newestFirst: Bool) {
        defer {
            self.rows = rows
            self.newestFirst = newestFirst
        }
        guard let id, !rows.contains(id), let previous = self.rows.firstIndex(of: id) else { return }
        let remaining = Set(rows)
        self.id = self.rows.dropFirst(previous + 1).first(where: remaining.contains)
            ?? self.rows.prefix(previous).last(where: remaining.contains)
            ?? (newestFirst ? rows.first : rows.last)
    }

    public mutating func move(_ direction: Direction) {
        guard let id, let index = rows.firstIndex(of: id) else {
            id = newestFirst ? rows.first : rows.last
            return
        }
        let next = direction == .up ? max(0, index - 1) : min(rows.count - 1, index + 1)
        self.id = rows[next]
    }

    public mutating func clear() {
        id = nil
    }
}
