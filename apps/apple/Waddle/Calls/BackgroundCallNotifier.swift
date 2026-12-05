import Foundation
import WaddleKit

/// Rings for an account that is not shown. The ringer and the system's
/// call screen belong to the shown account, so such a call is a
/// notification with Accept and Decline and the notification sound,
/// wherever the app is; accepting it shows its account.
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

    /// Follows the call slot of an account that is not shown. One call at
    /// a time on this device: while the shown account has one, another
    /// account's caller hears busy.
    func follow(
        _ state: CallState, isDoNotDisturb: Bool, for account: Account, isShownAccountBusy: Bool,
        callerName: (BareJID) -> String, decline: @escaping @MainActor (String) async -> Void
    ) {
        guard case .incoming = state, let sid = state.sid else { return show(nil, for: account) }
        if isShownAccountBusy {
            show(nil, for: account)
            Task { await decline(sid) }
            return
        }
        guard case .ring(let ring) = CallAlert(state: state, isDoNotDisturb: isDoNotDisturb) else {
            return show(nil, for: account)
        }
        show(Ring(sid: ring.sid, callerName: callerName(ring.from), isVideo: ring.isVideo), for: account)
    }

    /// What `account`'s call slot asks for now; nil once the call is
    /// answered, declined, gone, or the account is shown.
    func show(_ ring: Ring?, for account: Account) {
        if let sid = posted[account.key], sid != ring?.sid {
            notifications.clearIncomingCall(sid: sid)
            posted[account.key] = nil
        }
        guard let ring, posted[account.key] == nil else { return }
        notifications.postIncomingCall(
            sid: ring.sid, callerName: ring.callerName, isVideo: ring.isVideo, for: account, isAudible: true)
        posted[account.key] = ring.sid
    }
}
