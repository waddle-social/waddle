/// The first conversation surface eligible to handle Escape.
public enum ConversationEscape {
    public enum Target: Equatable, Sendable {
        case presentation, inspector
    }

    public static func target(hasPresentation: Bool, hasInspector: Bool) -> Target? {
        if hasPresentation { return .presentation }
        return hasInspector ? .inspector : nil
    }
}
