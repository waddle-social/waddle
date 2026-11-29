/// Selects a message for the numbered quick reaction shortcuts.
public struct MessageReactionMode: Sendable {
    public enum Key: Equatable, Sendable {
        case up, down, number(Int), escape, delete
    }

    public enum Effect: Equatable, Sendable {
        case ignored, handled, toggle(String)
    }

    public private(set) var selectedID: String?

    public init() {}

    public mutating func begin(at newestID: String?) {
        if selectedID == nil { selectedID = newestID }
    }

    public mutating func update(rows: [String], newestID: String?) {
        if let selectedID, !rows.contains(selectedID) { self.selectedID = newestID }
    }

    public mutating func cancel() {
        selectedID = nil
    }

    public mutating func handle(_ key: Key, rows: [String]) -> Effect {
        guard let selectedID else { return .ignored }
        switch key {
        case .up, .down:
            guard let index = rows.firstIndex(of: selectedID) else { return .ignored }
            let next = key == .up ? max(0, index - 1) : min(rows.count - 1, index + 1)
            self.selectedID = rows[next]
        case let .number(number):
            let choices = MessageActions.quickReactions
            guard (1...choices.count).contains(number), rows.contains(selectedID) else { return .ignored }
            cancel()
            return .toggle(choices[number - 1])
        case .escape, .delete:
            cancel()
        }
        return .handled
    }
}
