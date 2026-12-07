import Foundation
import UserNotifications
@testable import WaddleKit
import XCTest
@testable import Waddle

final class PushNotificationRoutingTests: XCTestCase {
    func testRemoteRouteRetainsServerAndAccount() throws {
        let owner = PushRegistrationStore.Owner(
            server: URL(string: "https://routing-tests.waddle.test")!,
            account: BareJID(parsing: "penguin@waddle.test")!
        )
        let registration = PushRegistration(serviceJID: "push.waddle.test", node: "routing-test-node", deviceID: "routing-test-device")
        defer { PushRegistrationStore.forget(owner, kind: .voip) }
        PushRegistrationStore.save(registration, token: "token", environment: .sandbox, appID: "test.voip", for: owner, kind: .voip)

        let target = try XCTUnwrap(NotificationController.target(from: [
            "waddle": ["v": 1, "class": "dm", "node": registration.node, "conversation": "puffin@waddle.test"]
        ]))
        XCTAssertEqual(target.owner, owner)
        XCTAssertEqual(target.route, .origin(owner.server, owner.account))
        XCTAssertEqual(target.account, owner.account)
        XCTAssertEqual(target.conversation, .direct(BareJID(parsing: "puffin@waddle.test")!))
    }

    func testLocalRouteKeepsItsAccountAndConversation() throws {
        let target = try XCTUnwrap(NotificationController.target(from: [
            "account": "penguin@waddle.test", "conversation": "puffin@waddle.test", "kind": "direct"
        ]))
        XCTAssertNil(target.owner)
        // Posted before accounts had keys: the JID alone names it.
        XCTAssertEqual(target.route, .jid(BareJID(parsing: "penguin@waddle.test")!))
        XCTAssertEqual(target.account, BareJID(parsing: "penguin@waddle.test"))
        XCTAssertEqual(target.conversation, .direct(BareJID(parsing: "puffin@waddle.test")!))
    }

    /// The same JID can be an account on two servers; the key says which.
    func testLocalRouteNamesItsAccountByKey() throws {
        let account = Account(origin: URL(string: "https://rawkode.chat")!, jid: BareJID(parsing: "rawkode@waddle.social")!)
        let userInfo: [AnyHashable: Any] = [
            "account": "rawkode@waddle.social", "accountKey": account.key.rawValue,
            "conversation": "puffin@waddle.test", "kind": "direct",
        ]
        let target = try XCTUnwrap(NotificationController.target(from: userInfo))
        XCTAssertEqual(target.route, .key(account.key))
        XCTAssertEqual(NotificationController.accountTarget(from: userInfo), .key(account.key))
    }

    func testARingNamesItsAccount() {
        let account = Account(origin: URL(string: "https://rawkode.chat")!, jid: BareJID(parsing: "rawkode@rawkode.chat")!)
        XCTAssertEqual(
            NotificationController.accountTarget(from: ["account": "rawkode@rawkode.chat", "accountKey": account.key.rawValue, "call": "sid"]),
            .key(account.key)
        )
        XCTAssertNil(NotificationController.accountTarget(from: ["call": "sid"]))
    }

    /// The shown account's ring is played by the app, so its notification
    /// is silent. An account that is not shown has no ringer: its
    /// notification is the only thing to hear.
    func testOnlyARingForAnAccountThatIsNotShownCarriesASound() {
        let account = Account(origin: URL(string: "https://rawkode.chat")!, jid: BareJID(parsing: "rawkode@rawkode.chat")!)
        let shown = NotificationController.incomingCallContent(
            sid: "sid", callerName: "Ann", isVideo: false, account: account, isAudible: false)
        let background = NotificationController.incomingCallContent(
            sid: "sid", callerName: "Ann", isVideo: true, account: account, isAudible: true)
        XCTAssertNil(shown.sound)
        XCTAssertNotNil(background.sound)
        XCTAssertEqual(background.title, "Ann")
        XCTAssertEqual(background.body, "Incoming video call")
        XCTAssertEqual(NotificationController.accountTarget(from: background.userInfo), .key(account.key))
    }

    func testMessageNotificationsInTheSameRoomGroupByAccount() throws {
        let account = Account(origin: URL(string: "https://first.waddle.test")!, jid: BareJID(parsing: "penguin@waddle.test")!)
        let other = Account(origin: URL(string: "https://second.waddle.test")!, jid: account.jid)
        let accounts = AccountRegistry(accounts: [account, other])
        let room = ConversationID.room(BareJID(parsing: "ice@rooms.waddle.test")!)
        let first = IncomingAlert(conversation: room, conversationTitle: "Ice", senderName: "Ann", body: "Hello",
                                  messageID: "message-1", notificationID: "push-1", mentionsMe: false)
        let next = IncomingAlert(conversation: room, conversationTitle: "Ice", senderName: "Ben", body: "Hi",
                                 messageID: "message-2", notificationID: "push-2", mentionsMe: false)
        let content = NotificationController.messageContent(first, for: account, accounts: accounts, showsPreviews: true, playSound: false)
        let nextContent = NotificationController.messageContent(next, for: account, accounts: accounts, showsPreviews: true, playSound: false)
        let otherContent = NotificationController.messageContent(first, for: other, accounts: accounts, showsPreviews: true, playSound: false)
        XCTAssertFalse(content.threadIdentifier.isEmpty)
        XCTAssertEqual(content.threadIdentifier, nextContent.threadIdentifier)
        XCTAssertNotEqual(content.threadIdentifier, otherContent.threadIdentifier)
        XCTAssertEqual(content.title, "#Ice")
        XCTAssertEqual(content.subtitle, "Ann · penguin@waddle.test (https://first.waddle.test)")
        XCTAssertEqual(otherContent.subtitle, "Ann · penguin@waddle.test (https://second.waddle.test)")
        XCTAssertEqual(content.body, "Hello")
        XCTAssertEqual(NotificationController.target(from: content.userInfo)?.route, .key(account.key))
    }

    func testDirectMessagesNameTheAccountOnlyOnMultiAccountInstall() {
        let account = Account(origin: URL(string: "https://waddle.test")!, jid: BareJID(parsing: "penguin@waddle.test")!)
        let other = Account(origin: account.origin, jid: BareJID(parsing: "puffin@waddle.test")!)
        let direct = ConversationID.direct(BareJID(parsing: "ann@waddle.test")!)
        let alert = IncomingAlert(conversation: direct, conversationTitle: "Ann", senderName: "Ann", body: "Hi",
                                  messageID: "message", notificationID: "push", mentionsMe: true)
        let single = NotificationController.messageContent(alert, for: account, accounts: .init(accounts: [account]),
                                                            showsPreviews: true, playSound: true)
        let multiple = NotificationController.messageContent(alert, for: account, accounts: .init(accounts: [account, other]),
                                                              showsPreviews: false, playSound: false)
        XCTAssertEqual(single.title, "Ann")
        XCTAssertEqual(single.subtitle, "")
        XCTAssertEqual(single.body, "Hi")
        XCTAssertNotNil(single.sound)
        XCTAssertEqual(multiple.title, "Ann")
        XCTAssertEqual(multiple.subtitle, "penguin@waddle.test")
        XCTAssertEqual(multiple.body, "Mentioned you")
        XCTAssertNil(multiple.sound)
        // Adding an account should not change the group for existing messages.
        XCTAssertEqual(single.threadIdentifier, multiple.threadIdentifier)
    }

    func testIncomingCallNamesTheAccountOnMultiAccountInstall() {
        let account = Account(origin: URL(string: "https://waddle.test")!, jid: BareJID(parsing: "penguin@waddle.test")!)
        let other = Account(origin: account.origin, jid: BareJID(parsing: "puffin@waddle.test")!)
        let content = NotificationController.incomingCallContent(
            sid: "sid", callerName: "Ann", isVideo: false, account: account, isAudible: false,
            accounts: .init(accounts: [account, other]))
        XCTAssertEqual(content.title, "Ann")
        XCTAssertEqual(content.subtitle, "penguin@waddle.test")
        XCTAssertEqual(content.body, "Incoming voice call")
        XCTAssertEqual(NotificationController.accountTarget(from: content.userInfo), .key(account.key))
    }

    func testReadClearingUsesAccountAndConversationRatherThanPresentationThread() {
        let account = Account(origin: URL(string: "https://first.waddle.test")!, jid: BareJID(parsing: "penguin@waddle.test")!)
        let other = Account(origin: URL(string: "https://second.waddle.test")!, jid: account.jid)
        let accounts = AccountRegistry(accounts: [account, other])
        let room = ConversationID.room(BareJID(parsing: "ice@rooms.waddle.test")!)
        let direct = ConversationID.direct(room.jid)
        let alert = IncomingAlert(conversation: room, conversationTitle: "Ice", senderName: "Ann", body: "Hi",
                                  messageID: "message", notificationID: "push", mentionsMe: false)
        let content = NotificationController.messageContent(alert, for: account, accounts: accounts,
                                                            showsPreviews: true, playSound: false)
        let otherContent = NotificationController.messageContent(alert, for: other, accounts: accounts,
                                                                 showsPreviews: true, playSound: false)
        let belongs: (AccountTarget) -> Bool = { accounts.resolve($0)?.key == account.key }
        XCTAssertTrue(NotificationController.shouldClear(content, conversation: room, where: belongs))
        XCTAssertFalse(NotificationController.shouldClear(otherContent, conversation: room, where: belongs))
        XCTAssertFalse(NotificationController.shouldClear(content, conversation: direct, where: belongs))

        // The previous build used an unscoped thread but included routing metadata.
        content.threadIdentifier = room.description
        XCTAssertTrue(NotificationController.shouldClear(content, conversation: room, where: belongs))
        otherContent.threadIdentifier = room.description
        XCTAssertFalse(NotificationController.shouldClear(otherContent, conversation: room, where: belongs))
    }

    func testReadClearingCoversAnOwnedPushButNotAnotherAccountsPush() {
        let account = Account(origin: URL(string: "https://push-first.waddle.test")!, jid: BareJID(parsing: "penguin@waddle.test")!)
        let other = Account(origin: URL(string: "https://push-second.waddle.test")!, jid: account.jid)
        let accounts = AccountRegistry(accounts: [account, other])
        let owner = PushRegistrationStore.Owner(server: account.origin, account: account.jid)
        let otherOwner = PushRegistrationStore.Owner(server: other.origin, account: other.jid)
        let registration = PushRegistration(serviceJID: "push.waddle.test", node: "clearing-first-node", deviceID: "first-device")
        let otherRegistration = PushRegistration(serviceJID: "push.waddle.test", node: "clearing-second-node", deviceID: "second-device")
        defer {
            PushRegistrationStore.forget(owner)
            PushRegistrationStore.forget(otherOwner)
        }
        PushRegistrationStore.save(registration, token: "token", environment: .sandbox, appID: "test", for: owner)
        PushRegistrationStore.save(otherRegistration, token: "token", environment: .sandbox, appID: "test", for: otherOwner)

        let room = ConversationID.room(BareJID(parsing: "ice@rooms.waddle.test")!)
        let push = UNMutableNotificationContent()
        // The Push Service uses the bare JID, not the local thread identifier.
        push.threadIdentifier = room.jid.description
        push.userInfo = ["waddle": ["v": 1, "class": "personal_mention", "node": registration.node, "conversation": room.jid.description]]
        let belongs: (AccountTarget) -> Bool = { accounts.resolve($0)?.key == account.key }
        XCTAssertTrue(NotificationController.shouldClear(push, conversation: room, where: belongs))
        push.userInfo = ["waddle": ["v": 1, "class": "personal_mention", "node": otherRegistration.node, "conversation": room.jid.description]]
        XCTAssertFalse(NotificationController.shouldClear(push, conversation: room, where: belongs))
        // An unresolved push must not accidentally clear under the wrong account.
        push.userInfo = ["waddle": ["v": 1, "class": "personal_mention", "node": "unknown-node", "conversation": room.jid.description]]
        XCTAssertFalse(NotificationController.shouldClear(push, conversation: room, where: belongs))
    }

    func testReadClearingCoversAnOldNotificationWithoutAccountMetadata() {
        let room = ConversationID.room(BareJID(parsing: "ice@rooms.waddle.test")!)
        let old = UNMutableNotificationContent()
        old.threadIdentifier = room.description
        XCTAssertTrue(NotificationController.shouldClear(old, conversation: room, where: { _ in false }))
    }
}
