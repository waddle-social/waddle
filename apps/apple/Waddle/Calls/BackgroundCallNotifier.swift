import Foundation
import WaddleKit

/// Rings for an account that is not shown. The ringer and the system's
/// call screen belong to the shown account, so such a call is a
/// notification with Accept and Decline, wherever the app is; accepting it
/// shows its account.
@MainActor
final class BackgroundCallNotifier {
    struct Ring: Equatable {
        let sid: String
        let callerName: String
        let isVideo: Bool
    }

    private let notifications: NotificationController
    private var posted: [AccountKey: String] = [:]

    init(notifications: NotificationController) {
        self.notifications = notifications
    }

    /// What `account`'s call slot asks for now; nil once the call is
    /// answered, declined, gone, or the account is shown.
    func show(_ ring: Ring?, for account: Account) {
        if let sid = posted[account.key], sid != ring?.sid {
            notifications.clearIncomingCall(sid: sid)
            posted[account.key] = nil
        }
        guard let ring, posted[account.key] == nil else { return }
        notifications.postIncomingCall(sid: ring.sid, callerName: ring.callerName, isVideo: ring.isVideo, for: account)
        posted[account.key] = ring.sid
    }
}
