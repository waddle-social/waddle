import Observation

/// Save feedback for a conversation's notification controls.
@MainActor
@Observable
public final class NotificationSettingsSave {
    public private(set) var isSaving = false
    public private(set) var errorMessage: String?

    public init() {}

    public func dismissError() {
        errorMessage = nil
    }

    public func perform(for conversation: ConversationID, _ change: @MainActor () async throws -> Void) async {
        guard !isSaving else { return }
        isSaving = true
        errorMessage = nil
        defer { isSaving = false }

        do {
            try await change()
        } catch {
            errorMessage = ActionErrorCopy.message(
                for: error,
                fallback: "Couldn't save the setting. Try again in a moment.",
                notificationSettingsFor: conversation.kind
            )
        }
    }
}
