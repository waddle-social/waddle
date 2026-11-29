/// The preference state when a user asks for system notification permission.
public struct NotificationPermissionRequest: Sendable {
    private let notificationsEnabled: Bool
    private let preferenceRevision: Int

    public init(notificationsEnabled: Bool, preferenceRevision: Int) {
        self.notificationsEnabled = notificationsEnabled
        self.preferenceRevision = preferenceRevision
    }

    /// Apply a grant only if the user hasn't changed the preference while waiting.
    public func shouldEnable(after permission: NotificationControl.Permission, currentRevision: Int) -> Bool {
        !notificationsEnabled && permission == .granted && preferenceRevision == currentRevision
    }
}
