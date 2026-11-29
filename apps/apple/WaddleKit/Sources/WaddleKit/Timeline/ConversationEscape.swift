/// The first conversation surface eligible to handle Escape.
public enum ConversationEscape {
    public enum Target: Equatable, Sendable {
        case presentation, inspector
    }

    public enum InspectorDismissal: Equatable, Sendable {
        case detailsDestination, route
    }

    public static func target(hasPresentation: Bool, hasInspector: Bool) -> Target? {
        if hasPresentation { return .presentation }
        return hasInspector ? .inspector : nil
    }

    public static func inspectorDismissal(hasInspector: Bool, hasDetailsDestination: Bool) -> InspectorDismissal? {
        guard hasInspector else { return nil }
        return hasDetailsDestination ? .detailsDestination : .route
    }
}
