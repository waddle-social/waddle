import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

private let carol = bare("carol@waddle.test")

private func occupantPresence(_ nick: String, realJID: BareJID?, displayName: String? = nil, codes: Set<Int> = []) -> WirePresence {
    WirePresence(
        from: room.with(resource: nick)!,
        kind: .available,
        occupant: .init(affiliation: .member, role: .participant, realJID: realJID.map { jid("\($0)/phone") }, statusCodes: codes),
        displayName: displayName
    )
}

/// #2917: people are shown by the display name the identity provider
/// gives them (XEP-0172, stamped by the server) and identified by bare JID.
@MainActor
@Suite("Display names")
struct DisplayNameTests {
    private func online(_ port: FakePort = FakePort()) -> SessionCoordinator {
        let coordinator = SessionCoordinator(account: me, port: port)
        coordinator.status.connection = .online
        coordinator.isSendReady = true
        coordinator.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: room, name: "general")]))
        return coordinator
    }

    // MARK: - The resolver

    @Test func theCoresNameWinsThenOneSeenThenTheLocalpart() {
        var core: [BareJID: String] = [:]
        let names = DisplayNameStore(lookup: { core[$0] })
        #expect(names.displayName(of: bob) == nil)
        #expect(names.name(of: bob) == "bob")

        names.record("  Bob Seen  ", for: bob)
        #expect(names.name(of: bob) == "Bob Seen")
        names.record("   ", for: bob)
        #expect(names.name(of: bob) == "Bob Seen", "a blank name records nothing")

        core[bob] = "Bob Builder"
        #expect(names.name(of: bob) == "Bob Builder")
        #expect(names.name(of: bare("waddle.test")) == "waddle.test")
    }

    @Test func anOccupantIsShownByItsStampedNameElseItsAccountsElseItsNick() {
        let names = DisplayNameStore(lookup: { $0 == carol ? "Carol Core" : nil })
        func occupant(_ nick: String, _ jid: BareJID?, _ name: String? = nil) -> Occupant {
            Occupant(nick: nick, availability: .available, status: nil, affiliation: .member, role: .participant,
                     realJID: jid, hats: [], displayName: name)
        }
        #expect(names.name(of: occupant("bob", bob, "Bob Builder")) == "Bob Builder")
        #expect(names.name(of: occupant("carol", carol)) == "Carol Core")
        #expect(names.name(of: occupant("ghost", nil)) == "ghost")
        #expect(occupant("bob", bob, " ").name == "bob")
    }

    @Test func aRowsAuthorIsItsStampedNameElseTheAccountsElseItsLabel() {
        let names = DisplayNameStore(lookup: { $0 == bob ? "Bob Builder" : nil })
        var stamped = roomMessage("hi", from: "bob", stanzaID: "s1")
        stamped.senderDisplayName = "Bobby"
        stamped.authorRealJID = bob
        var known = roomMessage("hi", from: "bob", stanzaID: "s2")
        known.authorRealJID = bob
        let unknown = roomMessage("hi", from: "bob", stanzaID: "s3")
        func row(_ message: WireMessage) -> TimelineItem {
            TimelineItem(id: message.identity.stanzaID?.id ?? "", conversation: roomConversation, isMine: false,
                         message: message, body: "hi")
        }
        #expect(row(stamped).authorName == "Bobby")
        #expect(names.authorName(of: row(stamped)) == "Bobby")
        #expect(names.authorName(of: row(known)) == "Bob Builder")
        #expect(names.authorName(of: row(unknown)) == "bob")
        #expect(row(unknown).authorLabel == "bob")
    }

    @Test func aBareJIDNickOfAnotherDomainsAccountReadsAsItsLocalpart() {
        let names = DisplayNameStore()
        let guest = roomMessage("hi", from: "rawkode@rawkode.academy", stanzaID: "g1")
        let row = TimelineItem(id: "g1", conversation: roomConversation, isMine: false, message: guest, body: "hi")
        #expect(row.authorLabel == "rawkode")
        #expect(names.authorName(of: row) == "rawkode")
        let occupant = Occupant(nick: "rawkode@rawkode.academy", availability: .available, status: nil,
                                affiliation: .member, role: .participant, realJID: nil, hats: [], displayName: nil)
        #expect(names.name(of: occupant) == "rawkode")
        #expect(occupant.name == "rawkode")
        #expect(names.name(of: nil, nick: "rawkode@rawkode.academy") == "rawkode")
        #expect(DisplayNames.handle("@") == "@")
    }

    // MARK: - The session

    @Test func aReadySessionLearnsTheAccountsOwnNameFromItsVCard() async {
        let port = FakePort()
        port.ownProfileDetails = .success(ProfileDetails(fullName: "Alice Liddell"))
        let coordinator = SessionCoordinator(account: me, port: port)
        coordinator.start()
        coordinator.handle(.connected)
        await eventually { coordinator.isSendReady }
        await coordinator.readyTask?.value
        #expect(coordinator.names.displayName(of: me.jid) == "Alice Liddell")
        await coordinator.stop()
    }

    @Test func stampedNamesLabelRowsAndAreLearnedForTheirAuthor() {
        let coordinator = online()
        coordinator.handle(.presence(occupantPresence("carol", realJID: carol, displayName: "Carol Jones")))
        #expect(coordinator.names.name(of: carol) == "Carol Jones")
        #expect(coordinator.presence.occupant(named: "carol", in: room)?.name == "Carol Jones")

        var message = directMessage("yo", from: jid("bob@waddle.test/laptop"), to: jid("alice@waddle.test/phone"), id: "d1")
        message.senderDisplayName = "Bob Builder"
        coordinator.route(message)
        #expect(coordinator.timelines.timeline(for: bobConversation).items.first?.authorName == "Bob Builder")
        #expect(coordinator.names.name(of: bob) == "Bob Builder")
        #expect(coordinator.directory.title(for: bobConversation) == "Bob Builder")
    }

    @Test func unstampedRowsTakeTheNameTheCoreKnows() async {
        let port = FakePort()
        port.displayNames[bob] = "Bob Builder"
        port.displayNames[me.jid] = "Alice Liddell"
        let coordinator = online(port)
        var alerts: [IncomingAlert] = []
        coordinator.onAlert = { alerts.append($0) }

        coordinator.route(directMessage("yo", from: jid("bob@waddle.test/laptop"), to: jid("alice@waddle.test/phone"), id: "d1"))
        await coordinator.send(Draft(text: "hello"), in: bobConversation)

        let items = coordinator.timelines.timeline(for: bobConversation).items
        #expect(items.map(\.authorName) == ["Bob Builder", "Alice Liddell"])
        #expect(alerts.map(\.senderName) == ["Bob Builder"])
        #expect(alerts.map(\.conversationTitle) == ["Bob Builder"])
        #expect(coordinator.ownName == "Alice Liddell")
    }

    @Test func reactorsAreNamedByTheirStampedName() {
        let coordinator = online()
        coordinator.route(roomMessage("hi", from: "bob", stanzaID: "s1"))
        var reacted = reaction(["👍"], to: "s1", from: "bob")
        reacted.senderDisplayName = "Bob Builder"
        coordinator.route(reacted)
        let row = coordinator.timelines.timeline(for: roomConversation).items.first
        #expect(row?.reactions.first?.reactors == ["Bob Builder"])
    }

    @Test func typingIsShownByDisplayName() {
        let coordinator = online()
        coordinator.handle(.presence(occupantPresence("carol", realJID: carol, displayName: "Carol Jones")))
        var typing = roomMessage(nil, from: "carol", stanzaID: "t1")
        typing.chatState = .composing
        coordinator.route(typing)
        #expect(coordinator.typing.names(in: roomConversation) == ["Carol Jones"])
    }

    // MARK: - Who a mention identifies

    @Test func onlyOurBareJIDOrABroadcastMentionsUs() {
        let coordinator = online()
        var byJID = roomMessage("@Alice Liddell look", from: "bob", stanzaID: "m1")
        byJID.references = [Reference(kind: .mention, uri: "xmpp:alice@waddle.test", begin: 0, end: 14)]
        var byNick = roomMessage("@alice look", from: "bob", stanzaID: "m2")
        byNick.references = [Reference(kind: .mention, uri: "xmpp:\(room)/alice", begin: 0, end: 6)]
        let plain = roomMessage("@alice plain", from: "bob", stanzaID: "m3")
        for message in [byJID, byNick, plain] {
            coordinator.route(message)
        }
        let rows = Dictionary(uniqueKeysWithValues: coordinator.timelines.timeline(for: roomConversation).items.map { ($0.body, $0) })
        #expect(coordinator.mentionsMe(rows["@Alice Liddell look"]!))
        #expect(!coordinator.mentionsMe(rows["@alice look"]!), "our nick in the room is the room's address, not us")
        #expect(!coordinator.mentionsMe(rows["@alice plain"]!))
        #expect(coordinator.unread.mentionCount(for: roomConversation) == 1)
    }

    @Test func plainNickTextIsNoMentionAndAReferenceReadsAsTheDisplayName() {
        func row(_ body: String, references: [Reference]) -> TimelineItem {
            var message = roomMessage(body, from: "bob", stanzaID: UUID().uuidString)
            message.references = references
            return TimelineItem(id: "r", conversation: roomConversation, isMine: false, message: message, body: body)
        }
        #expect(RichTextLayout.blocks(for: row("hey @alice", references: []), account: me) == [
            .paragraph([RichSegment(text: "hey @alice", styles: [])]),
        ])
        #expect(RichTextLayout.blocks(
            for: row("hey @alice", references: [Reference(kind: .mention, uri: "xmpp:\(room)/alice", begin: 4, end: 10)]),
            account: me
        ) == [.paragraph([
            RichSegment(text: "hey ", styles: []),
            RichSegment(text: "@alice", styles: [.mention(.someone)]),
        ])])

        let mentioned = row("hi @carol and @alice!", references: [
            Reference(kind: .mention, uri: "xmpp:\(carol)", begin: 3, end: 9),
            Reference(kind: .mention, uri: "xmpp:\(me.jid)", begin: 14, end: 20),
        ])
        #expect(RichTextLayout.mentionedAccounts(in: mentioned) == [carol, me.jid])
        let names = [carol: "Carol Jones", me.jid: "alice"]
        #expect(RichTextLayout.blocks(for: mentioned, account: me, mentionNames: names) == [.paragraph([
            RichSegment(text: "hi ", styles: []),
            RichSegment(text: "@Carol Jones", styles: [.mention(.someone, label: "@Carol Jones")]),
            RichSegment(text: " and ", styles: []),
            RichSegment(text: "@alice", styles: [.mention(.me)]),
            RichSegment(text: "!", styles: []),
        ])])
    }

    // MARK: - Picking and typing mentions

    @Test func aPickedMentionInsertsTheDisplayNameAndReferencesTheBareJID() throws {
        let carolHere = Occupant(nick: "carol", availability: .available, status: nil, affiliation: .member,
                                 role: .participant, realJID: carol, hats: [], displayName: "Carol Jones")
        let candidates = MentionCandidates.matching("jon", occupants: [carolHere], ownNick: "alice", ownJID: me.jid)
        let candidate = try #require(candidates.first)
        #expect(candidates.count == 1)
        #expect(candidate.name == "Carol Jones")
        #expect(candidate.detail == "carol")
        #expect(MentionCandidates.matching("caro", occupants: [carolHere], ownNick: "alice").map(\.name) == ["Carol Jones"])

        let text = "hi @jon"
        let trigger = try #require(ComposerSuggestionTrigger.find(in: text, selection: 7..<7))
        let suggestion = ComposerSuggestion.mention(candidate)
        let edit = suggestion.accept(in: text, replacing: trigger.replacementRange)
        #expect(edit.text == "hi @Carol Jones ")
        let recorded = try #require(suggestion.recordedMention)
        #expect(recorded.token == "@Carol Jones")
        let located = RecordedDraftReferences(mentions: [recorded]).located(in: edit.text)
        #expect(located.mentions == [MentionDraft(target: .user(carol), range: 3..<15)])
        #expect(located.wireReferences(offset: 0) == [Reference(kind: .mention, uri: "xmpp:\(carol)", begin: 3, end: 15)])
    }

    @Test func twoPeopleWithOneNameAreBothOffered() {
        let sam = bare("sam@waddle.test")
        let other = bare("sam2@waddle.test")
        let candidates = MentionCandidates.matching(
            "sam", occupants: [], ownNick: "alice",
            directoryUsers: [
                UserSearchResult(jid: sam, username: "sam", displayName: "Sam Lee"),
                UserSearchResult(jid: other, username: "sam2", displayName: "Sam Lee"),
            ],
            ownJID: me.jid
        )
        #expect(candidates.map(\.jid) == [sam, other])
        #expect(candidates.map(\.detail) == ["sam", "sam2"])
    }

    @Test func typedMentionDirectoriesCarryDisplayNames() async {
        let port = FakePort()
        let coordinator = online(port)
        coordinator.handle(.presence(occupantPresence("alice", realJID: me.jid, codes: [110])))
        coordinator.handle(.presence(occupantPresence("carol", realJID: carol, displayName: "Carol Jones")))

        await coordinator.send(Draft(text: "@Carol Jones hi"), in: roomConversation)

        #expect(port.sent.last?.options.mentionDirectory == MentionDirectory(
            targets: [MentionDirectory.Target(label: "carol", jid: carol, displayName: "Carol Jones")],
            broadcasts: true
        ))
    }
}
