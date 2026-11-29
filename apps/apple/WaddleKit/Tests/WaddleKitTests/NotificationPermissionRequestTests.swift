import Testing

@testable import WaddleKit

struct NotificationPermissionRequestTests {
    @Test func grantEnablesNotificationsWhenTheyWereOffAndThePreferenceHasNotChanged() {
        let request = NotificationPermissionRequest(notificationsEnabled: false, preferenceRevision: 4)
        #expect(request.shouldEnable(after: .granted, currentRevision: 4))
    }

    @Test func grantDoesNotRewriteAnAlreadyEnabledPreference() {
        let request = NotificationPermissionRequest(notificationsEnabled: true, preferenceRevision: 4)
        #expect(!request.shouldEnable(after: .granted, currentRevision: 4))
    }

    @Test(arguments: [NotificationControl.Permission.denied, .undetermined])
    func permissionMustBeGranted(permission: NotificationControl.Permission) {
        let request = NotificationPermissionRequest(notificationsEnabled: false, preferenceRevision: 4)
        #expect(!request.shouldEnable(after: permission, currentRevision: 4))
    }

    @Test func aLaterPreferenceChangeWinsOverTheGrant() {
        let request = NotificationPermissionRequest(notificationsEnabled: false, preferenceRevision: 4)
        #expect(!request.shouldEnable(after: .granted, currentRevision: 6))
    }
}
