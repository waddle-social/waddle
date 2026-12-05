import Foundation
import WaddleKit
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

    func testReadClearingCoversALocalAlertAndAPush() {
        let room = ConversationID.room(BareJID(parsing: "ice@rooms.waddle.test")!)
        XCTAssertEqual(
            NotificationController.threadIdentifiers(of: room),
            ["room:ice@rooms.waddle.test", "ice@rooms.waddle.test"]
        )
    }
}
