import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("RFC 7622 addresses")
struct JIDTests {
    @Test func parsesFullJID() {
        let parsed = JID(parsing: "Alice@Waddle.Test/Phone")
        #expect(parsed?.bare.localpart == "alice")
        #expect(parsed?.bare.domain == "waddle.test")
        #expect(parsed?.resource == "Phone")
    }

    @Test func resourceKeepsSlashesAndAts() {
        let parsed = JID(parsing: "room@muc.waddle.test/nick/with@odd")
        #expect(parsed?.bare == BareJID(parsing: "room@muc.waddle.test"))
        #expect(parsed?.resource == "nick/with@odd")
    }

    @Test func domainOnly() {
        #expect(BareJID(parsing: "waddle.test")?.localpart == nil)
    }

    @Test func rejectsInvalid() {
        #expect(JID(parsing: "") == nil)
        #expect(JID(parsing: "@waddle.test") == nil)
        #expect(JID(parsing: "alice@") == nil)
        #expect(JID(parsing: "alice@waddle.test/") == nil)
        #expect(BareJID(parsing: "alice@waddle.test/phone") == nil)
    }

    @Test func routesGroupchatByRoomAndNick() {
        let mine = me.route(from: jid("general@muc.waddle.test/alice"), to: nil, isGroupchat: true, isMucUser: false)
        #expect(mine == MessageRoute(conversation: roomConversation, isMine: true))
        let theirs = me.route(from: jid("general@muc.waddle.test/bob"), to: nil, isGroupchat: true, isMucUser: false)
        #expect(theirs?.isMine == false)
    }

    @Test func routesDirectToThePeer() {
        let incoming = me.route(from: jid("bob@waddle.test/laptop"), to: jid("alice@waddle.test/phone"), isGroupchat: false, isMucUser: false)
        #expect(incoming == MessageRoute(conversation: bobConversation, isMine: false))
        // A carbon of our own send from another device routes to the peer.
        let carbon = me.route(from: jid("alice@waddle.test/desktop"), to: jid("bob@waddle.test"), isGroupchat: false, isMucUser: false)
        #expect(carbon == MessageRoute(conversation: bobConversation, isMine: true))
    }

    @Test func mucUserTrafficHasNoRoute() {
        // XEP-0045 private message received from an occupant JID.
        #expect(me.route(from: jid("general@muc.waddle.test/bob"), to: jid("alice@waddle.test/phone"), isGroupchat: false, isMucUser: true) == nil)
        // Mediated invite or decline from the bare room.
        #expect(me.route(from: jid("general@muc.waddle.test"), to: jid("alice@waddle.test"), isGroupchat: false, isMucUser: true) == nil)
        // A carbon of our own private message.
        #expect(me.route(from: jid("alice@waddle.test/desktop"), to: jid("general@muc.waddle.test/bob"), isGroupchat: false, isMucUser: true) == nil)
        // The marker alone decides: the same addressing without it is 1:1.
        let unmarked = me.route(from: jid("general@muc.waddle.test/bob"), to: jid("alice@waddle.test/phone"), isGroupchat: false, isMucUser: false)
        #expect(unmarked == MessageRoute(conversation: .direct(room), isMine: false))
    }

    @Test func mentionReferenceResolvesJID() {
        let reference = Reference(kind: .mention, uri: "xmpp:bob@waddle.test", begin: 0, end: 4)
        #expect(reference.mentionedJID?.bare == bob)
        let broadcast = Reference(kind: .mention, uri: "xmpp:@everyone", begin: 0, end: 9)
        #expect(broadcast.mentionedJID == nil)
    }

    /// RFC 5122: a `#` or `?` in a localpart is percent-encoded, so it does
    /// not end the JID; a raw one starts the fragment or query (#1373).
    @Test func mentionURIEncodesTheLocalpartAndReadsItBack() {
        for raw in ["issue#42@waddle.test", "what?@waddle.test", "jürgen@waddle.test"] {
            let target = BareJID(parsing: raw)!
            let uri = Reference.mentionURI(for: target)
            #expect(!uri.dropFirst("xmpp:".count).contains { $0 == "?" || $0 == "#" })
            #expect(Reference(kind: .mention, uri: uri, begin: 0, end: 1).mentionedJID?.bare == target)
        }
        #expect(Reference.mentionURI(for: bob) == "xmpp:bob@waddle.test")
        let fragment = Reference(kind: .mention, uri: "xmpp:bob@waddle.test#top", begin: 0, end: 4)
        #expect(fragment.mentionedJID?.bare == bob)
    }
}
