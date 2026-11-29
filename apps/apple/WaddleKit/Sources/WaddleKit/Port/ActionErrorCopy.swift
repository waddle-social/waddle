/// Short, plain copy for a failed action.
public enum ActionErrorCopy {
    public static func message(
        for error: Error,
        fallback: String,
        notificationSettingsFor kind: ConversationKind? = nil
    ) -> String {
        switch error {
        case PlanningWorkspace.OperationError.busy:
            return "Another action is in progress. Try again."
        case PlanningCalendar.ExportError.noScheduledItems:
            return "Add a date to the event or an itinerary entry before exporting."
        default:
            break
        }
        guard let port = error as? PortError else { return fallback }
        switch port {
        case .notConnected: return "You're offline. Try again when you're connected."
        case .timeout: return "The server took too long to answer. Try again."
        case .rejected: return "The server declined this request."
        case .invalidRequest: return "That doesn't look right. Check it and try again."
        case .failed: return fallback
        case .notificationSettingsStorageMismatch:
            switch kind {
            case .room:
                return "This room's notification settings were saved by an older version of Waddle. Ask a server admin to reset them."
            case .direct:
                return "Your direct-message notification settings were saved by an older version of Waddle, so they couldn't be saved. Ask a server admin to reset them."
            case nil:
                return fallback
            }
        }
    }
}
