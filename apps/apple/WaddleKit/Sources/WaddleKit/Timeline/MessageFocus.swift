/// The keyboard cursor in one feed or thread. Row IDs are in visual order.
public struct MessageFocus: Sendable {
    public enum Direction: Sendable {
        case up, down
    }

    /// Returns the new window's cursor rows in display order so the next key can move immediately.
    public typealias WindowMove = (TimelineWindow.Direction) -> (id: String, rows: [String])?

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

    @discardableResult
    public mutating func move(_ direction: Direction, beyondWindow: WindowMove? = nil) -> Bool {
        let next: String?
        if let id, let index = rows.firstIndex(of: id) {
            let position = direction == .up ? max(0, index - 1) : min(rows.count - 1, index + 1)
            next = rows[position]
        } else {
            next = newestFirst ? rows.first : rows.last
        }
        guard id == next, let beyondWindow else {
            id = next
            return id != nil
        }

        let chronological: TimelineWindow.Direction = (direction == .up) != newestFirst ? .older : .newer
        guard let destination = beyondWindow(chronological) else { return id != nil }
        rows = destination.rows
        id = destination.id
        return true
    }

    public mutating func clear() {
        id = nil
    }

    public static func rowID(for item: TimelineItem) -> String? {
        item.callAnchor == nil || item.tombstone != nil ? item.presentationID : nil
    }

    /// Finds the nearest eligible row past an edge of the current timeline window.
    @MainActor
    public static func rowID(
        beyond window: Range<Int>, direction: TimelineWindow.Direction, in timeline: ConversationTimeline
    ) -> String? {
        let count = timeline.feedIndex.count
        switch direction {
        case .older:
            for position in (0..<min(window.lowerBound, count)).reversed() {
                if let id = rowID(for: timeline.feedItem(at: position)) { return id }
            }
        case .newer:
            for position in min(window.upperBound, count)..<count {
                if let id = rowID(for: timeline.feedItem(at: position)) { return id }
            }
        }
        return nil
    }
}
