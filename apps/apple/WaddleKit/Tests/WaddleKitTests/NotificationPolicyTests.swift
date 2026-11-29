import Testing

@testable import WaddleKit

struct NotificationPolicyTests {
    @Test(arguments: ["dm", "dm_mention", "personal_mention", "channel_mention", "active_channel_mention", "notify_all"])
    func messagePushClassesUseMessagePolicy(notificationClass: String) {
        #expect(NotificationPolicy.Kind(notificationClass: notificationClass) == .message)
    }

    @Test func callPushClassesUseTheirOwnPolicies() {
        #expect(NotificationPolicy.Kind(notificationClass: "call") == .incomingCall)
        #expect(NotificationPolicy.Kind(notificationClass: "missed_call") == .missedCall)
    }

    @Test func absentOrUnknownPushClassesUseMessagePolicy() {
        #expect(NotificationPolicy.Kind(notificationClass: nil) == .message)
        #expect(NotificationPolicy.Kind(notificationClass: "unknown") == .message)
    }

    @Test(arguments: [true, false])
    func doNotDisturbSuppressesMessageAlertsAndSounds(soundsEnabled: Bool) {
        let policy = NotificationPolicy(kind: .message, isDoNotDisturb: true, messageSoundsEnabled: soundsEnabled)
        #expect(!policy.showAlert)
        #expect(!policy.playSound)
    }

    @Test func messagesCanShowAndSound() {
        let policy = NotificationPolicy(kind: .message, isDoNotDisturb: false)
        #expect(policy.showAlert)
        #expect(policy.playSound)
    }

    @Test func turningOffMessageSoundsKeepsTheAlert() {
        let policy = NotificationPolicy(kind: .message, isDoNotDisturb: false, messageSoundsEnabled: false)
        #expect(policy.showAlert)
        #expect(!policy.playSound)
    }

    @Test func turningOffNotificationsSuppressesMessageAlertsAndSounds() {
        let policy = NotificationPolicy(kind: .message, isDoNotDisturb: false, notificationsEnabled: false)
        #expect(!policy.showAlert)
        #expect(!policy.playSound)
    }

    @Test func doNotDisturbSuppressesIncomingCallBannersAndRingtones() {
        let policy = NotificationPolicy(kind: .incomingCall, isDoNotDisturb: true)
        #expect(!policy.showAlert)
        #expect(!policy.playSound)
    }

    @Test func incomingCallsStillAlertWhenMessageNotificationsAndSoundsAreOff() {
        let policy = NotificationPolicy(
            kind: .incomingCall, isDoNotDisturb: false, notificationsEnabled: false, messageSoundsEnabled: false
        )
        #expect(policy.showAlert)
        #expect(policy.playSound)
    }

    @Test func missedCallPushesKeepTheirAlertUnderDoNotDisturb() {
        let policy = NotificationPolicy(kind: .missedCall, isDoNotDisturb: true, messageSoundsEnabled: false)
        #expect(policy.showAlert)
        #expect(policy.playSound)
    }

    @Test func turningOffNotificationsSuppressesMissedCallPushes() {
        let policy = NotificationPolicy(kind: .missedCall, isDoNotDisturb: false, notificationsEnabled: false)
        #expect(!policy.showAlert)
        #expect(!policy.playSound)
    }
}
