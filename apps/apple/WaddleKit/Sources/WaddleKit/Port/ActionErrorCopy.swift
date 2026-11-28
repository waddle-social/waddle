/// Short, plain copy for a failed action.
public enum ActionErrorCopy {
    public static func message(
        for error: Error,
        fallback: String,
        notificationSettingsFor kind: ConversationKind? = nil
    ) -> String {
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
                return "This room's settings node was created by an older client. Ask a server admin to delete the node so Waddle can re-create it."
            case .direct:
                return "Your direct-message notification settings couldn't be saved — their storage was created by an incompatible older client."
            case nil:
                return fallback
            }
        }
    }
}
