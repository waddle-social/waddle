import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct ThreadCallAnchorTests {
    private let bob = jid("bob@example.test/phone")
    private let first = ThreadKey(room: room, threadID: "first-call")
    private let account = AccountIdentity(jid: me.jid, nick: me.nick, resource: "phone")

    @Test func discussionJoinUsesOnlyTheVerifiedLiveRoomThread() async throws {
        let (session, port) = fixture()
        port.callResults["groupPresence"] = false
        announce(first, in: session)
        func discussion(_ id: String, ended: Bool = false) -> Discussion {
            Discussion(partner: room, threadID: id, title: "Call", author: nil, lastActivity: nil,
                       unread: 0, replyCount: 0, call: .init(kind: .room, hasVideo: true, ended: ended))
        }
        #expect(session.joinableAnnouncement(for: discussion("other")) == nil)
        #expect(session.joinableAnnouncement(for: discussion(first.threadID, ended: true)) == nil)
        let live = try #require(session.joinableAnnouncement(for: discussion(first.threadID)))
        await session.joinCall(at: live)
        #expect(port.callSends.first == .groupPresence(room, me.nick, .init(state: .preparing)))
    }

    @Test func aHistoricalFetchedAnchorCannotJoinTheUnannouncedCurrentCall() async throws {
        let (session, port) = fixture()
        await load(first, in: session, port: port)

        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.calls.groupPresence.hasCall(in: room))
        #expect(session.timelines.timeline(for: roomConversation).items.isEmpty)
        #expect(session.callAnchorCard(for: root)?.title == "Video call")
        #expect(session.callAnchorCard(for: root)?.action == nil)
        await session.joinCall(at: root)
        #expect(port.callSends.isEmpty)
    }

    @Test func theIndependentlyObservedLiveAnnouncementCanBeJoinedFromItsFetchedRoot() async throws {
        let (session, port) = fixture()
        port.callResults["groupPresence"] = false
        announce(first, in: session)
        session.timelines.clear()
        await load(first, in: session, port: port)

        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.timelines.timeline(for: roomConversation).items.isEmpty)
        #expect(session.callAnchorCard(for: root)?.action == .join)
        await session.joinCall(at: root)
        #expect(port.callSends.first == .groupPresence(room, me.nick, .init(state: .preparing)))
    }

    @Test func ownPresenceEchoCannotBindAReplacementCallAfterReconnect() async throws {
        let (session, port) = fixture()
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == .join)

        let joining = Task { await session.joinCall(at: root) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.first == preparing }
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))
        await eventually { port.callSends.last?.verb == "groupInitiate" }
        try #require(port.callSends.last?.verb == "groupInitiate")
        let sid = try #require(session.calls.state.sid)
        let identity = try #require(account.fullJID?.description)
        let token = callToken("""
            {"sub":"\(identity)","video":{"roomJoin":true,"room":"\(room)"}}
            """)
        let join = CallJoin(url: groupJoin.url, room: room.description, identity: identity, token: token)
        session.handle(.call(CallEvent(from: groupMixer, sid: sid, kind: .sessionAccept(join: join, media: callAudio))))
        await joining.value
        try #require(session.calls.state.isInGroupCall(in: room))
        #expect(session.callAnchorCard(for: root)?.title == "Live video call")

        session.handle(.disconnected)
        #expect(session.calls.state.isInGroupCall(in: room))
        #expect(session.callAnchorCard(for: root)?.isLive == false)
        session.handle(.connected)
        session.handle(.presence(ownPresence()))
        session.handle(.presence(ownPresence(.init(isPreparing: false, media: callAudio))))
        let replayed = ThreadKey(room: room, threadID: "unseen-self-announcement")
        announce(replayed, in: session, initiator: account.jid)
        let replayedRoot = try #require(session.threadRoot(of: replayed.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: replayedRoot)?.isLive == false)
        // A ended during the gap. B's occupant has the same nick and JID.
        session.handle(.presence(activePresence))
        #expect(session.callAnchorCard(for: root)?.isLive == false)

        let card = try #require(session.callAnchorCard(for: root))
        #expect(card.title == "Video call")
        #expect(card.headcount == nil)
        #expect(card.action == nil)

        await session.calls.hangUp()
        #expect(session.calls.groupPresence.hasCall(in: room))
        #expect(session.callAnchorCard(for: root)?.isLive == false)
        #expect(session.callAnchorCard(for: root)?.action == nil)
        let sendsAfterHangUp = port.callSends
        port.callResults["groupPresence"] = false
        await session.joinCall(at: root)
        #expect(port.callSends == sendsAfterHangUp)
    }

    @Test func anUnrelatedEndCannotAccountForAnUnannouncedPeriod() async throws {
        let (session, port) = fixture()
        port.callResults["groupPresence"] = false
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        let unrelated = ThreadKey(room: room, threadID: "unobserved-earlier-call")
        session.handle(.message(end(unrelated, at: date(0))))
        session.handle(.presence(activePresence))
        announce(first, in: session)

        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        let card = try #require(session.callAnchorCard(for: root))
        #expect(card.title == "Video call")
        #expect(card.headcount == nil)
        #expect(card.action == nil)
        await session.joinCall(at: root)
        #expect(port.callSends.isEmpty)
    }

    @Test func anUnrelatedPairWithADifferentInitiatorCannotAccountForAnUnannouncedPeriod() throws {
        let (session, _) = fixture()
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        let unrelated = ThreadKey(room: room, threadID: "unobserved-earlier-call")
        announce(unrelated, in: session, started: date(0), initiator: jid("alice@example.test").bare)
        session.handle(.message(end(unrelated, at: date(1))))

        session.handle(.presence(activePresence))
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == nil)
    }

    @Test func anUnseenAnnouncementOlderThanAVerifiedCallCannotBindOrDisplaceItsSuccessor() throws {
        let (session, _) = fixture()
        announce(first, in: session, started: date(2))
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.message(end(first, at: date(3))))
        session.handle(.presence(activePresence))

        let old = ThreadKey(room: room, threadID: "unseen-earlier-call")
        announce(old, in: session, started: date(1))
        let oldRoot = try #require(session.threadRoot(of: old.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: oldRoot)?.action == nil)

        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session, started: date(4))
        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == .join)
    }

    @Test(arguments: [false, true])
    func theNextPeriodCanBindAfterBothMissedAnnouncementsAndTheirExactEnds(endsFirst: Bool) throws {
        let (session, _) = fixture()
        let departed = WirePresence(from: activePresence.from, kind: .unavailable)
        session.handle(.presence(departed))
        session.handle(.presence(activePresence))
        session.handle(.presence(departed))

        let second = ThreadKey(room: room, threadID: "second-call")
        let ends = [end(second, at: date(2.5)), end(first, at: date(1.5))]
        if endsFirst { ends.forEach { session.handle(.message($0)) } }
        announce(first, in: session)
        announce(second, in: session)
        if !endsFirst { ends.forEach { session.handle(.message($0)) } }

        session.handle(.presence(activePresence))
        let third = ThreadKey(room: room, threadID: "third-call")
        announce(third, in: session, started: date(3))

        let root = try #require(session.threadRoot(of: third.threadID, in: roomConversation))
        let card = try #require(session.callAnchorCard(for: root))
        #expect(card.title == "Live video call")
        #expect(card.headcount == 1)
        #expect(card.action == .join)
    }

    @Test func aSiblingMujiSnapshotAfterSelfPresenceDoesNotWitnessTheStart() throws {
        let session = SessionCoordinator(account: account, port: FakePort(), handlesCalls: true)
        session.status.connection = .online
        session.handle(.presence(ownPresence()))
        session.handle(.presence(WirePresence(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: account.jid.with(resource: "desktop"), statusCodes: [110]),
            groupCall: .init(isPreparing: false, media: callAudio)
        )))
        var announcement = archive(first).messages[0]
        announcement.source = .live
        announcement.timestamp = nil
        announcement.callThread?.initiator = account.jid
        session.handle(.message(announcement))

        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.calls.groupPresence.hasCall(in: room))
        #expect(session.callAnchorCard(for: root)?.isLive == false)
        #expect(session.callAnchorCard(for: root)?.headcount == nil)
        #expect(session.callAnchorCard(for: root)?.action == nil)
    }

    @Test func anEndForAnUnheardAnnouncementCannotResolveTheClosedPeriod() throws {
        let (session, _) = fixture()
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.message(end(first, at: date(1.5))))
        session.handle(.presence(activePresence))

        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)
        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == nil)
    }

    @Test func lateEndsCanClearTheBacklogButCannotBindAnOpenPeriod() throws {
        let (session, _) = fixture()
        let departed = WirePresence(from: activePresence.from, kind: .unavailable)
        session.handle(.presence(departed))
        session.handle(.presence(activePresence))
        announce(first, in: session)
        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)
        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == nil)

        session.handle(.message(end(first, at: date(1.5))))

        #expect(session.callAnchorCard(for: root)?.action == nil)
        session.handle(.message(end(second, at: date(2.5))))
        session.handle(.presence(departed))

        session.handle(.presence(activePresence))
        let third = ThreadKey(room: room, threadID: "third-call")
        announce(third, in: session, started: date(3))
        let freshRoot = try #require(session.threadRoot(of: third.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: freshRoot)?.action == .join)
    }

    @Test func delayedAnnouncementsFromTwoUnresolvedCallsCannotBindTheCurrentRoster() async throws {
        let (session, port) = fixture()
        port.callResults["groupPresence"] = false
        let departed = WirePresence(from: activePresence.from, kind: .unavailable)
        session.handle(.presence(departed))
        session.handle(.presence(activePresence))
        session.handle(.presence(departed))
        session.handle(.presence(activePresence))

        announce(first, in: session)
        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)
        session.handle(.message(end(first, at: date(1))))

        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        let card = try #require(session.callAnchorCard(for: root))
        #expect(card.title == "Video call")
        #expect(card.headcount == nil)
        #expect(card.action == nil)
        await session.joinCall(at: root)
        #expect(port.callSends.isEmpty)
    }

    @Test func aDistinctAnnouncementCanBindAfterAnEndInTheSameSecond() throws {
        let (session, _) = fixture()
        announce(first, in: session, started: date(2))
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.message(end(first, at: date(2))))
        session.handle(.presence(activePresence))

        announce(first, in: session, started: date(2))
        let oldRoot = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: oldRoot)?.action == nil)

        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)
        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        let card = try #require(session.callAnchorCard(for: root))
        #expect(card.title == "Live video call")
        #expect(card.headcount == 1)
        #expect(card.action == .join)
    }

    @Test func replayingAnEarlierCallsEndDoesNotResolveAnUnheardSuccessor() throws {
        let (session, _) = fixture()
        announce(first, in: session)
        let departed = WirePresence(from: activePresence.from, kind: .unavailable)
        session.handle(.presence(departed))
        session.handle(.presence(activePresence))
        session.handle(.presence(departed))
        session.handle(.presence(activePresence))
        session.handle(.message(end(first, at: date(1.5))))
        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)

        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == nil)
    }

    @Test func roomHistoryEndsAnAlreadyLoadedArchiveOnlyCallHeader() async throws {
        let (session, port) = fixture()
        await load(first, in: session, port: port)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.title == "Video call")
        var end = archive(first).messages[0]
        end.source = .archive(mamID: "end-first")
        end.identity = .init(messageID: "end-first")
        end.body = nil
        end.callThread = nil
        end.callThreadEnded = .init(anchorID: "anchor-first-call", duration: 14)
        port.historyPages = [ArchivePage(messages: [end], first: "end-first", isComplete: true)]

        await session.loadLatest(roomConversation)

        #expect(session.callAnchorCard(for: root)?.title == "Call ended · 14s")
    }

    @Test func aDelayedRoomAnnouncementCannotIdentifyTheCurrentCall() async throws {
        let (session, _) = fixture()
        var delayed = archive(first).messages[0]
        delayed.source = .live
        session.handle(.message(delayed))

        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == nil)
    }

    @Test func aReplayedLiveAnnouncementCannotIdentifyASuccessorCallByTheSamePerson() async throws {
        let (session, _) = fixture()
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == .join)

        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.presence(activePresence))
        announce(first, in: session)
        #expect(session.callAnchorCard(for: root)?.action == nil)
        announce(ThreadKey(room: room, threadID: "second-call"), in: session)
        #expect(session.callAnchorCard(for: root)?.title == "Video call")
    }

    @Test func aLateAnnouncementFromAnUnobservedCallCannotIdentifyTheNextCall() async throws {
        let (session, _) = fixture()
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.presence(activePresence))
        announce(first, in: session)

        let oldRoot = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: oldRoot)?.action == nil)
        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)

        let currentRoot = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: oldRoot)?.action == nil)
        #expect(session.callAnchorCard(for: currentRoot)?.action == nil)
    }

    @Test func aDelayedAnnouncementCannotBindItsSuccessorAfterRejoiningTheRoom() async throws {
        let (session, port) = fixture()
        let own = ownPresence()
        session.handle(.presence(WirePresence(from: own.from, kind: .unavailable, occupant: own.occupant)))
        #expect(!session.presence.joinedRooms.contains(room))

        session.handle(.presence(ownPresence()))
        session.handle(.presence(activePresence))
        announce(first, in: session)
        let oldRoot = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: oldRoot)?.isLive == false)
        port.callResults["groupPresence"] = false
        await session.joinCall(at: oldRoot)
        #expect(port.callSends.isEmpty)

        let second = ThreadKey(room: room, threadID: "second-call")
        announce(second, in: session)
        let root = try #require(session.threadRoot(of: second.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.isLive == false)
    }

    @Test func aCallStartedByThisDeviceKeepsItsLiveHeaderWhileAPeerRemains() async throws {
        let (session, port) = fixture(peerPresent: false)
        port.heldCallVerbs = ["groupPresence"]
        let joining = Task { await session.joinGroupCall(in: room, video: false) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.first == preparing }
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))
        port.releaseCallSends()
        let active = CallSend.groupPresence(room, me.nick, .init(state: .active(video: false)))
        await eventually { port.callSends.last == active }

        // The room broadcasts the announcement before returning the sender's echo.
        announce(first, in: session, initiator: account.jid)
        let cardBeforeEcho = session.threadRoot(of: first.threadID, in: roomConversation).flatMap { session.callAnchorCard(for: $0) }
        #expect(cardBeforeEcho?.isLive == true)
        #expect(cardBeforeEcho?.action == nil)
        session.handle(.presence(activePresence))
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.presence(ownPresence(.init(isPreparing: false, media: callAudio))))
        port.heldCallVerbs = []
        port.releaseCallSends()
        await eventually { port.callSends.last?.verb == "groupInitiate" }
        try #require(port.callSends.last?.verb == "groupInitiate")
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.isLive == true)

        let sid = try #require(session.calls.state.sid)
        let identity = try #require(account.fullJID?.description)
        let token = callToken("""
            {"sub":"\(identity)","video":{"roomJoin":true,"room":"\(room)"}}
            """)
        let join = CallJoin(url: groupJoin.url, room: room.description, identity: identity, token: token)
        session.handle(.call(CallEvent(from: groupMixer, sid: sid, kind: .sessionAccept(join: join, media: callAudio))))
        #expect(await joining.value)
        session.handle(.presence(activePresence))
        #expect(session.callAnchorCard(for: root)?.headcount == 2)

        await session.calls.hangUp()
        #expect(session.callAnchorCard(for: root)?.headcount == 1)
        #expect(session.callAnchorCard(for: root)?.action == .join)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.handle(.connected)
        session.handle(.presence(activePresence))
        session.handle(.presence(ownPresence()))
        #expect(session.callAnchorCard(for: root)?.isLive == false)
    }

    @Test(arguments: [false, true])
    func aRejectedInitialAdvertisementDoesNotPreventTheNextCallFromBinding(leftWhileSending: Bool) async throws {
        let (session, port) = fixture(peerPresent: false)
        port.heldCallVerbs = ["groupPresence"]
        let rejected = Task { await session.joinGroupCall(in: room, video: false) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.last == preparing }
        port.callResults["groupPresence"] = false
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))
        port.releaseCallSends()
        let active = CallSend.groupPresence(room, me.nick, .init(state: .active(video: false)))
        await eventually { port.callSends.last == active }
        if leftWhileSending {
            let own = ownPresence()
            session.handle(.presence(WirePresence(from: own.from, kind: .unavailable, occupant: own.occupant)))
            session.handle(.presence(own))
        }
        port.heldCallVerbs = []
        port.releaseCallSends()
        #expect(await rejected.value == false)

        let call = ThreadKey(room: room, threadID: "peer-start-after-rejected-send")
        session.handle(.presence(activePresence))
        announce(call, in: session)
        let root = try #require(session.threadRoot(of: call.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == .join)
    }

    @Test func aPeerCanWinTheStartWhileThisDevicePublishesActivePresence() async throws {
        let (session, port) = fixture(peerPresent: false)
        port.heldCallVerbs = ["groupPresence"]
        port.callResults["groupInitiate"] = false
        let joining = Task { await session.joinGroupCall(in: room, video: false) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.last == preparing }
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))
        port.releaseCallSends()
        let active = CallSend.groupPresence(room, me.nick, .init(state: .active(video: false)))
        await eventually { port.callSends.last == active }

        session.handle(.presence(activePresence))
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.isLive == true)
        port.heldCallVerbs = []
        port.releaseCallSends()
        #expect(await joining.value == false)
        #expect(session.callAnchorCard(for: root)?.action == .join)
    }

    @Test(arguments: [false, true])
    func aCallEndingOrBeingReplacedDuringDiscoveryNeverStartsGroupSetup(replaced: Bool) async throws {
        let (session, port) = fixture(holdMixer: true)
        port.callResults["groupPresence"] = false
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == .join)

        let joining = Task { await session.joinCall(at: root) }
        await eventually { port.groupCallMixerLookups == [room] }
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        if replaced {
            session.handle(.presence(activePresence))
            announce(ThreadKey(room: room, threadID: "second-call"), in: session)
        }
        port.groupCallMixerRequests.isHolding = false
        port.groupCallMixerRequests.release()

        await joining.value
        #expect(port.groupCallMixerLookups == [room])
        #expect(port.callSends.isEmpty)
        #expect(session.calls.state == .idle)
    }

    @Test func aCallMarkedEndedByRoomHistoryDuringDiscoveryDoesNotStartGroupSetup() async throws {
        let (session, port) = fixture(holdMixer: true)
        port.callResults["groupPresence"] = false
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        let anchorID = try #require(root.identity.originID)

        let joining = Task { await session.joinCall(at: root) }
        await eventually { port.groupCallMixerLookups == [room] }
        var fastening = WireMessage(
            source: .archive(mamID: "ended-fastening"),
            type: .groupchat,
            from: jid(room.description),
            to: me.fullJID,
            identity: MessageIdentity(messageID: "ended"),
            timestamp: date(15)
        )
        fastening.callThreadEnded = CallThreadEnded(anchorID: anchorID, duration: 14)
        session.timelines.ingest(fastening)
        #expect(session.calls.groupPresence.hasCall(in: room))
        #expect(session.callAnchorCard(for: root)?.title == "Call ended · 14s")

        port.groupCallMixerRequests.isHolding = false
        port.groupCallMixerRequests.release()
        await joining.value
        #expect(port.callSends.isEmpty)
    }

    @Test func aCallThatEndsWhilePreparingIsNeverAdvertisedAgain() async throws {
        let (session, port) = fixture()
        port.callResults["groupInitiate"] = false
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))

        let joining = Task { await session.joinCall(at: root) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.first == preparing }
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))

        await joining.value
        #expect(port.callSends == [preparing, .groupPresence(room, me.nick, .init(state: .left))])
    }

    @Test func aCallThatEndsWhilePublishingPresenceDoesNotReachTheMixer() async throws {
        let (session, port) = fixture()
        port.heldCallVerbs = ["groupPresence"]
        port.callResults["groupInitiate"] = false
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))

        let joining = Task { await session.joinCall(at: root) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.first == preparing }
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))
        port.releaseCallSends()

        let active = CallSend.groupPresence(room, me.nick, .init(state: .active(video: false)))
        await eventually { port.callSends.last == active }
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        port.heldCallVerbs = []
        port.releaseCallSends()

        await joining.value
        #expect(!port.callSends.contains { $0.verb == "groupInitiate" })
    }

    @Test func aMixerAcceptAfterTheSelectedCallEndsLeavesAndTerminatesTheSession() async throws {
        let (session, port) = fixture()
        announce(first, in: session)
        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        let anchorID = try #require(root.identity.originID)

        let joining = Task { await session.joinCall(at: root) }
        let preparing = CallSend.groupPresence(room, me.nick, .init(state: .preparing))
        await eventually { port.callSends.first == preparing }
        session.handle(.presence(ownPresence(.init(isPreparing: true, media: nil))))
        await eventually { port.callSends.last?.verb == "groupInitiate" }
        try #require(port.callSends.last?.verb == "groupInitiate")
        let sid = try #require(session.calls.state.sid)

        // Hold the accept until the room has ended the selected call.
        session.handle(.presence(WirePresence(from: activePresence.from, kind: .unavailable)))
        var end = WireMessage(source: .live, type: .groupchat, from: jid(room.description),
            to: account.fullJID, identity: MessageIdentity(messageID: "ended"))
        end.callThreadEnded = CallThreadEnded(anchorID: anchorID, duration: 14)
        session.handle(.message(end))
        #expect(session.callAnchorCard(for: root)?.title == "Call ended · 14s")

        let identity = try #require(account.fullJID?.description)
        let token = callToken("""
            {"sub":"\(identity)","video":{"roomJoin":true,"room":"\(room)"}}
            """)
        let join = CallJoin(url: groupJoin.url, room: room.description, identity: identity, token: token)
        session.handle(.call(CallEvent(from: groupMixer, sid: sid, kind: .sessionAccept(join: join, media: callAudio))))
        await joining.value

        #expect(!session.calls.state.isInGroupCall(in: room))
        #expect(Array(port.callSends.suffix(2)) == [
            .groupPresence(room, me.nick, .init(state: .left)), .groupTerminate(room, sid),
        ])
    }

    private func fixture(holdMixer: Bool = false, peerPresent: Bool = true) -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        port.groupCallMixerRequests.isHolding = holdMixer
        let session = SessionCoordinator(account: account, port: port, handlesCalls: true)
        session.status.connection = .online
        session.handle(.presence(ownPresence()))
        if peerPresent { session.handle(.presence(activePresence)) }
        return (session, port)
    }

    private func ownPresence(_ groupCall: GroupCallMarker? = nil) -> WirePresence {
        WirePresence(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: account.fullJID, statusCodes: [110]),
            groupCall: groupCall
        )
    }

    private var activePresence: WirePresence {
        WirePresence(
            from: room.with(resource: "Bob")!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: bob, statusCodes: []),
            groupCall: .init(isPreparing: false, media: .init(audio: true, video: true))
        )
    }

    private func load(_ thread: ThreadKey, in session: SessionCoordinator, port: FakePort) async {
        port.threadPages[thread.threadID] = archive(thread)
        await session.loadThreadHistory(thread)
    }

    private func announce(
        _ thread: ThreadKey, in session: SessionCoordinator, started: Date? = nil, initiator: BareJID? = nil
    ) {
        var live = archive(thread, started: started).messages[0]
        live.source = .live
        live.timestamp = nil
        if let initiator { live.callThread?.initiator = initiator }
        session.handle(.message(live))
    }

    private func end(_ thread: ThreadKey, at date: Date) -> WireMessage {
        var message = archive(thread).messages[0]
        message.source = .live
        message.identity = .init(messageID: "end-\(thread.threadID)")
        message.body = nil
        message.callThread = nil
        message.callThreadEnded = .init(anchorID: "anchor-\(thread.threadID)", ended: date)
        message.timestamp = nil
        return message
    }

    private func archive(_ thread: ThreadKey, started: Date? = nil) -> ArchivePage {
        let id = "anchor-\(thread.threadID)"
        let started = started ?? date(thread == first ? 1 : 2)
        var message = WireMessage(
            source: .archive(mamID: id),
            type: .groupchat,
            from: jid(room.description),
            to: me.jid.with(resource: "phone"),
            identity: MessageIdentity(originID: id, stanzaIDs: [StanzaID(id: id, by: room)]),
            timestamp: started,
            body: "Bob started a call",
            thread: thread.threadID
        )
        message.callThread = CallThreadAnchor(kind: .room, hasVideo: true, initiator: bob.bare, started: started)
        return ArchivePage(messages: [message], first: id, isComplete: true)
    }
}
