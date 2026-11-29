/// The first conversation surface eligible to handle Escape.
public enum ConversationEscape {
    public enum Target: Equatable, Sendable {
        case presentation, reactionMode, messageFocus, inspector
    }

    public static func target(
        hasPresentation: Bool, isReacting: Bool, hasMessageFocus: Bool, hasInspector: Bool
    ) -> Target? {
        if hasPresentation { return .presentation }
        if isReacting { return .reactionMode }
        if hasMessageFocus { return .messageFocus }
        return hasInspector ? .inspector : nil
    }
}
