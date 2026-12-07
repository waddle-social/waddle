import Foundation
import UserNotifications
import WaddleKit

/// Local notifications for incoming messages, with inline reply and
/// mark-read actions, grouped per account and conversation; and for a call that rings
/// while Waddle is not in front, with Accept and Decline.
@MainActor
final class NotificationController: NSObject {
    /// Each callback names the account the notification was posted for.
    var onOpenConversation: ((AccountTarget, ConversationID) -> Void)?
    var onReply: ((AccountTarget, ConversationID, String) async -> Void)?
    var onMarkRead: ((AccountTarget, ConversationID) async -> Void)?
    /// Accept or Decline on a call notification, with the call's session id.
    var onAnswerCall: ((AccountTarget, String) async -> Void)?
    var onDeclineCall: ((AccountTarget, String) async -> Void)?
    /// A tap on a call notification itself, for the account it rings on.
    var onShowCall: ((AccountTarget) async -> Void)?
    var showsPreviews = true
    /// The device's accounts, including those that are paused or need sign-in.
    var accounts: () -> AccountRegistry = { AccountRegistry() }
    var mayPresentForAccount: (AccountTarget) -> Bool = { _ in true }
    var isDoNotDisturb: (AccountTarget?) -> Bool = { _ in false }

    /// Whether the app is frontmost. Set by the scene phase.
    var isAppActive = true
    /// Only a live session for the push's account can replace its alert with
    /// the richer local XMPP notification.
    var hasLiveSession: ((AccountTarget) -> Bool)?
    var onAuthorizationResult: ((NotificationControl.Permission) -> Void)?
    var onPushAction: (@MainActor (PushRegistrationStore.Owner, AppState.NotificationAction) async -> Void)?

    private let center = UNUserNotificationCenter.current()
    private let preferences: Preferences
    private var authorizationRequest: Task<NotificationControl.Permission, Never>?

    typealias Target = (
        account: BareJID, conversation: ConversationID, owner: PushRegistrationStore.Owner?, route: AccountTarget
    )

    private enum Identifier {
        static let category = "waddle.message"
        static let reply = "waddle.reply"
        static let markRead = "waddle.mark-read"
        static let conversationKey = "conversation"
        static let kindKey = "kind"
        static let accountKey = "account"
        /// The account's `AccountKey`: its server as well as its JID.
        static let accountIDKey = "accountKey"
        static let callCategory = "waddle.call"
        static let acceptCall = "waddle.call.accept"
        static let declineCall = "waddle.call.decline"
        static let callKey = "call"
        /// The object the Push Service adds next to `aps`.
        static let pushRoutingKey = "waddle"
    }

    init(preferences: Preferences) {
        self.preferences = preferences
        super.init()
        center.delegate = self
        // Foreground: the app must be running with a live session to send;
        // a background wake could be suspended with the reply still queued.
        let reply = UNTextInputNotificationAction(
            identifier: Identifier.reply,
            title: "Reply",
            options: [.foreground],
            textInputButtonTitle: "Send",
            textInputPlaceholder: "Message"
        )
        let markRead = UNNotificationAction(identifier: Identifier.markRead, title: "Mark as Read", options: [])
        // Accept brings Waddle forward: the call needs the microphone and
        // somewhere to be seen. Decline is done from where the person is.
        let accept = UNNotificationAction(identifier: Identifier.acceptCall, title: "Accept", options: [.foreground])
        let decline = UNNotificationAction(identifier: Identifier.declineCall, title: "Decline", options: [.destructive])
        center.setNotificationCategories([
            UNNotificationCategory(identifier: Identifier.category, actions: [reply, markRead], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: Identifier.callCategory, actions: [accept, decline], intentIdentifiers: [], options: []),
        ])
    }

    /// Posts the ring for a call. The shown account's is silent: a Mac
    /// plays its own ring, and an iPhone or iPad rings through the
    /// system's call screen. A call on an account that is not shown has
    /// neither, so its notification is `isAudible`.
    func postIncomingCall(sid: String, callerName: String, isVideo: Bool, for account: Account, isAudible: Bool = false) {
        let content = Self.incomingCallContent(
            sid: sid, callerName: callerName, isVideo: isVideo, account: account, isAudible: isAudible, accounts: accounts())
        center.add(UNNotificationRequest(identifier: Self.callIdentifier(sid), content: content, trigger: nil))
    }

    nonisolated static func incomingCallContent(
        sid: String, callerName: String, isVideo: Bool, account: Account, isAudible: Bool,
        accounts: AccountRegistry = AccountRegistry()
    ) -> UNMutableNotificationContent {
        let content = UNMutableNotificationContent()
        content.title = callerName
        content.subtitle = accountLabel(for: account, in: accounts) ?? ""
        content.body = isVideo ? "Incoming video call" : "Incoming voice call"
        content.categoryIdentifier = Identifier.callCategory
        content.userInfo = [
            Identifier.accountKey: account.jid.description,
            Identifier.accountIDKey: account.key.rawValue,
            Identifier.callKey: sid,
        ]
        content.interruptionLevel = .timeSensitive
        // Whether it is heard is still the notification policy's call
        // (Do Not Disturb, notifications off) when it is presented.
        if isAudible { content.sound = .default }
        return content
    }

    /// The call was answered, declined or is gone: its ring goes with it.
    func clearIncomingCall(sid: String) {
        center.removePendingNotificationRequests(withIdentifiers: [Self.callIdentifier(sid)])
        center.removeDeliveredNotifications(withIdentifiers: [Self.callIdentifier(sid)])
    }

    private static func callIdentifier(_ sid: String) -> String { "call#\(sid)" }

    /// A tap on the ring itself only brings Waddle forward, on the call's
    /// account, where the dock shows the call.
    private func answerCall(_ action: String, sid: String, for account: AccountTarget) async {
        switch action {
        case Identifier.acceptCall: await onAnswerCall?(account, sid)
        case Identifier.declineCall: await onDeclineCall?(account, sid)
        default: await onShowCall?(account)
        }
    }

    func requestAuthorization() async -> NotificationControl.Permission {
        if let authorizationRequest { return await authorizationRequest.value }
        let request = Task {
            let permission = await currentPermission()
            guard permission == .undetermined else { return permission }
            _ = try? await center.requestAuthorization(options: [.alert, .badge, .sound])
            return await currentPermission()
        }
        authorizationRequest = request
        let permission = await request.value
        authorizationRequest = nil
        onAuthorizationResult?(permission)
        return permission
    }

    func refreshAuthorizationStatus() {
        Task {
            let permission = await currentPermission()
            guard authorizationRequest == nil else { return }
            onAuthorizationResult?(permission)
        }
    }

    private func currentPermission() async -> NotificationControl.Permission {
        let settings = await center.notificationSettings()
        switch settings.authorizationStatus {
        case .notDetermined: return .undetermined
        case .authorized, .provisional: return .granted
        #if os(iOS)
        case .ephemeral: return .granted
        #endif
        default: return .denied
        }
    }

    /// Posts `alert` for `account` unless the user is already looking at it.
    /// `sharedWithAnotherAccount`: another connected account is in the
    /// same room and posts the same message.
    func post(_ alert: IncomingAlert, for account: Account, isVisible: Bool, sharedWithAnotherAccount: Bool = false) {
        guard !isVisible else { return }
        let policy = policy(for: .message, account: .key(account.key))
        guard policy.showAlert else { return }
        let content = Self.messageContent(
            alert, for: account, accounts: accounts(), showsPreviews: showsPreviews, playSound: policy.playSound)
        // The same identifier as the push for this message, so whichever
        // arrives second replaces the first instead of adding a banner;
        // per account where two accounts would otherwise replace each other.
        let identifier = alert.requestIdentifier(for: account.key, sharedWithAnotherAccount: sharedWithAnotherAccount)
        let request = UNNotificationRequest(identifier: identifier, content: content, trigger: nil)
        center.add(request)
    }

    /// Content sent to the system for a local message notification.
    nonisolated static func messageContent(
        _ alert: IncomingAlert, for account: Account, accounts: AccountRegistry, showsPreviews: Bool, playSound: Bool
    ) -> UNMutableNotificationContent {
        let content = UNMutableNotificationContent()
        if alert.conversation.isRoom {
            content.title = "#\(alert.conversationTitle)"
            content.subtitle = alert.senderName
        } else {
            content.title = alert.senderName
        }
        if let label = accountLabel(for: account, in: accounts) {
            content.subtitle = content.subtitle.isEmpty ? label : "\(content.subtitle) · \(label)"
        }
        content.body = showsPreviews ? alert.body : hiddenPreview(mentionsMe: alert.mentionsMe)
        content.sound = playSound ? .default : nil
        content.threadIdentifier = "\(account.key):\(alert.conversation)"
        content.categoryIdentifier = Identifier.category
        content.userInfo = [
            Identifier.conversationKey: alert.conversation.jid.description,
            Identifier.kindKey: alert.conversation.isRoom ? "room" : "direct",
            Identifier.accountKey: account.jid.description,
            Identifier.accountIDKey: account.key.rawValue,
        ]
        if #available(iOS 15.0, macOS 12.0, *) {
            content.interruptionLevel = alert.mentionsMe ? .timeSensitive : .active
        }
        return content
    }

    /// Name an account when a device holds more than one. An address
    /// distinguishes two people on the same tenant; the server origin
    /// distinguishes the same address on different servers.
    nonisolated private static func accountLabel(for account: Account, in accounts: AccountRegistry) -> String? {
        guard accounts.accounts.count > 1 else { return nil }
        if accounts.accounts.contains(where: { $0.key != account.key && $0.jid == account.jid }) {
            return "\(account.jid) (\(account.origin.absoluteString))"
        }
        return account.jid.description
    }

    /// Removes delivered notifications for a conversation read as the
    /// account `belongs` picks. Two accounts can be in one room: reading it
    /// as one leaves the other's notifications. One that names no account
    /// (posted by a build without accounts) goes too.
    func clear(_ conversation: ConversationID, where belongs: @escaping @Sendable (AccountTarget) -> Bool) {
        center.getDeliveredNotifications { notifications in
            let identifiers = notifications
                .filter { Self.shouldClear($0.request.content, conversation: conversation, where: belongs) }
                .map(\.request.identifier)
            UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: identifiers)
        }
    }

    /// Use the route rather than the presentation thread ID: APNs and
    /// older builds may choose a different thread ID for the same room.
    nonisolated static func shouldClear(
        _ content: UNNotificationContent, conversation: ConversationID, where belongs: (AccountTarget) -> Bool
    ) -> Bool {
        if let target = target(from: content.userInfo) {
            return target.conversation == conversation && belongs(target.route)
        }
        // Older local alerts with no account metadata can go too. Never
        // clear a push whose owner is unknown or a malformed keyed alert.
        guard content.userInfo[Identifier.pushRoutingKey] == nil,
              content.userInfo[Identifier.accountIDKey] == nil,
              content.userInfo[Identifier.accountKey] == nil
        else { return false }
        return content.threadIdentifier == conversation.description || content.threadIdentifier == conversation.jid.description
    }

    /// Removes pending and delivered notifications of the account `belongs` picks:
    /// its local alerts and rings, and the pushes its registrations own.
    func clear(where belongs: @escaping (AccountTarget) -> Bool) async {
        func ids(of requests: [UNNotificationRequest]) -> [String] {
            requests.compactMap { request -> String? in
                let userInfo = request.content.userInfo
                guard let target = Self.accountTarget(from: userInfo), belongs(target) else { return nil }
                return request.identifier
            }
        }
        let pending = await center.pendingNotificationRequests()
        center.removePendingNotificationRequests(withIdentifiers: ids(of: pending))
        let delivered = await center.deliveredNotifications()
        center.removeDeliveredNotifications(withIdentifiers: ids(of: delivered.map(\.request)))
    }

    func clearAll() {
        center.removeAllPendingNotificationRequests()
        center.removeAllDeliveredNotifications()
        setBadge(0)
    }

    func setBadge(_ count: Int) {
        center.setBadgeCount(count)
    }

    private func policy(for kind: NotificationPolicy.Kind, account: AccountTarget?) -> NotificationPolicy {
        NotificationPolicy(
            kind: kind,
            isDoNotDisturb: isDoNotDisturb(account),
            notificationsEnabled: preferences.notificationsEnabled,
            messageSoundsEnabled: preferences.messageSounds.isEnabled
        )
    }

    nonisolated private static func hiddenPreview(mentionsMe: Bool) -> String {
        mentionsMe ? "Mentioned you" : "New message"
    }

    nonisolated private static func account(from userInfo: [AnyHashable: Any]) -> BareJID? {
        (userInfo[Identifier.accountKey] as? String).flatMap { BareJID(parsing: $0) }
    }

    /// The account a local notification was posted for: by key when it
    /// carries one, else (posted by an earlier build) by JID alone.
    nonisolated private static func localAccount(from userInfo: [AnyHashable: Any]) -> AccountTarget? {
        if let key = (userInfo[Identifier.accountIDKey] as? String).flatMap(AccountKey.init(rawValue:)) {
            return .key(key)
        }
        return account(from: userInfo).map(AccountTarget.jid)
    }

    /// The account any delivered notification belongs to.
    nonisolated static func accountTarget(from userInfo: [AnyHashable: Any]) -> AccountTarget? {
        if let local = localAccount(from: userInfo) { return local }
        return target(from: userInfo)?.route
    }

    /// The account and conversation a tapped notification leads to: the
    /// keys a local alert carries, else the routing object of an APNs push.
    nonisolated static func target(from userInfo: [AnyHashable: Any]) -> Target? {
        target(from: userInfo, pushRoute: push(from: userInfo)?.route)
    }

    nonisolated private static func target(from userInfo: [AnyHashable: Any], pushRoute: PushRoute?) -> Target? {
        if let account = account(from: userInfo), let route = localAccount(from: userInfo),
           let conversation = conversation(from: userInfo) {
            return (account, conversation, nil, route)
        }
        guard let pushRoute,
              let owner = PushRegistrationStore.account(forNode: pushRoute.node)
        else { return nil }
        return (owner.account, pushRoute.conversation, owner, .origin(owner.server, owner.account))
    }

    nonisolated private static func push(
        from userInfo: [AnyHashable: Any]
    ) -> (route: PushRoute?, kind: NotificationPolicy.Kind)? {
        guard let object = userInfo[Identifier.pushRoutingKey] as? [String: Any] else { return nil }
        let notificationClass = object["class"] as? String
        let route = PushRoute(
            version: object["v"] as? Int,
            node: object["node"] as? String,
            conversation: object["conversation"] as? String,
            notificationClass: notificationClass
        )
        return (route, NotificationPolicy.Kind(notificationClass: notificationClass))
    }

    nonisolated private static func conversation(from userInfo: [AnyHashable: Any]) -> ConversationID? {
        guard let raw = userInfo[Identifier.conversationKey] as? String,
              let jid = BareJID(parsing: raw)
        else { return nil }
        return (userInfo[Identifier.kindKey] as? String) == "room" ? .room(jid) : .direct(jid)
    }
}

extension NotificationController: UNUserNotificationCenterDelegate {
    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        let content = notification.request.content
        let isPush = notification.request.trigger is UNPushNotificationTrigger
        let userInfo = content.userInfo
        let push = isPush ? Self.push(from: userInfo) : nil
        let target = isPush ? Self.target(from: userInfo, pushRoute: push?.route) : nil
        // A valid message route without a locally owned push node cannot
        // be acted on. It may be a late push for an account just removed.
        if isPush, push?.route != nil, target == nil { return [] }
        let account = isPush ? target?.route : Self.localAccount(from: userInfo)
        let hasSound = content.sound != nil
        let kind: NotificationPolicy.Kind = if isPush {
            push?.kind ?? .message
        } else {
            content.categoryIdentifier == Identifier.callCategory ? .incomingCall : .message
        }
        return await MainActor.run {
            if let account, !self.mayPresentForAccount(account) { return [] }
            // A matching live session posts a richer local message alert.
            if self.isAppActive, let target, self.hasLiveSession?(target.route) == true {
                return []
            }
            let policy = self.policy(for: kind, account: account)
            guard policy.showAlert else { return [] }
            return policy.playSound && hasSound ? [.banner, .sound, .list] : [.banner, .list]
        }
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse
    ) async {
        // Parse before hopping: the userInfo dictionary is not Sendable.
        let userInfo = response.notification.request.content.userInfo
        if let sid = userInfo[Identifier.callKey] as? String {
            guard let account = Self.localAccount(from: userInfo) else { return }
            // Awaited, so the system keeps the app running until a Decline
            // from the background has been sent.
            await answerCall(response.actionIdentifier, sid: sid, for: account)
            return
        }
        guard let target = Self.target(from: userInfo) else { return }
        let (_, conversation, owner, account) = target
        let action = response.actionIdentifier
        let text = (response as? UNTextInputNotificationResponse)?.userText
        if let owner {
            let pushAction: AppState.NotificationAction
            switch action {
            case Identifier.reply:
                guard let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
                pushAction = .reply(conversation, text)
            case Identifier.markRead: pushAction = .markRead(conversation)
            default: pushAction = .open(conversation)
            }
            await onPushAction?(owner, pushAction)
            return
        }
        await MainActor.run {
            switch action {
            case Identifier.reply:
                guard let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
                Task { await self.onReply?(account, conversation, text) }
            case Identifier.markRead:
                Task { await self.onMarkRead?(account, conversation) }
            default:
                self.onOpenConversation?(account, conversation)
            }
        }
    }
}
