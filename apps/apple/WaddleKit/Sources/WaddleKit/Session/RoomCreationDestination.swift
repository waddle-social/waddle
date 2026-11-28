import Foundation

/// How a new room is named and created at its destination.
public enum RoomCreationDestination: Sendable {
    case standalone
    case space(Space)

    public func acceptsName(_ name: String) -> Bool {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        switch self {
        case .standalone: return RoomLocalpart.make(from: trimmed) != nil
        case .space: return !trimmed.isEmpty && !AdminName.isTooLong(trimmed)
        }
    }

    @MainActor
    public func create(name: String, summary: String?, using session: SessionCoordinator) async throws -> ConversationID {
        switch self {
        case .standalone: return try await session.createChannel(name: name, summary: summary)
        case let .space(space): return try await session.createChannel(name: name, summary: summary, in: space)
        }
    }
}
