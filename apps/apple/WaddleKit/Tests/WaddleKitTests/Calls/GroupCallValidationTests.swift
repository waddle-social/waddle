import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor @Suite("Group call validation") struct GroupCallValidationTests {
    @Test func aRoomWhoseServerHasNoCallServiceStillAllowsDirectCalls() async throws {
        let port = FakePort()
        port.groupCallMixers[groupRoom] = .some(nil)
        let store = CallStore(port: port, ownJID: { callOwn }, ownBareJID: callOwn.bare, newSid: { "g1" })
        #expect(await !store.joinGroupCall(in: groupRoom, media: callAudio, nick: "alice"))
        // The person asked to join, so they are told it did not happen.
        #expect(store.state == .ended(sid: "g1", reason: .error))
        #expect(port.callSends.isEmpty)
        #expect(store.lastError == "muji session initiate failed: the room's server has no call service")
        #expect(store.roomsWithoutCallService == [groupRoom])
        #expect(await store.startCall(to: callPeer.bare, media: callAudio))
        #expect(port.callSends == [.propose(callPeer.bare, "g1", callAudio)])
        store.clear()
        #expect(store.roomsWithoutCallService.isEmpty)
    }

    @Test func aRoomOnAnotherServerUsesThatServersMixer() async throws {
        let remoteRoom = try #require(BareJID(parsing: "chat@muc.elsewhere.test"))
        let remoteMixer = try #require(BareJID(parsing: "calls.elsewhere.test"))
        let port = FakePort()
        port.groupCallMixers[remoteRoom] = remoteMixer
        let store = CallStore(port: port, ownJID: { callOwn }, ownBareJID: callOwn.bare, newSid: { "g1" })
        #expect(try await store.groupCallMixer(for: remoteRoom) == remoteMixer)
        // Asked once per session.
        #expect(try await store.groupCallMixer(for: remoteRoom) == remoteMixer)
        #expect(port.groupCallMixerLookups == [remoteRoom])
        // The account's own mixer never ends the remote room's call.
        let joining = Task { await store.joinGroupCall(in: remoteRoom, media: callAudio, nick: "alice") }
        await eventually { port.callSends.count == 1 }
        store.handleGroupPresence(WirePresence(
            from: remoteRoom.with(resource: "alice")!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: callOwn, statusCodes: []),
            groupCall: GroupCallMarker(isPreparing: true, media: nil)))
        await eventually { port.callSends.count == 3 }
        #expect(port.groupMixersAddressed == [remoteMixer])
        let remoteJoin = CallJoin(
            url: groupJoin.url, room: remoteRoom.description, identity: groupJoin.identity,
            token: callToken(#"{"sub":"alice@waddle.test/waddle-apple-1","video":{"roomJoin":true,"room":"chat@muc.elsewhere.test"}}"#))
        store.handle(CallEvent(from: groupMixer, sid: "g1", kind: .sessionAccept(join: remoteJoin, media: callAudio)))
        store.handle(CallEvent(from: remoteMixer.with(resource: "mixer")!, sid: "g1", kind: .sessionAccept(join: remoteJoin, media: callAudio)))
        #expect(await joining.value)
        #expect(store.state == .inGroup(GroupCall(room: remoteRoom, sid: "g1", media: callAudio, join: remoteJoin, nick: "alice")))
        store.clear()
    }

    @Test func aFailedLookupIsAskedAgain() async throws {
        let port = FakePort()
        port.groupCallMixerLookupFails = true
        let store = CallStore(port: port, ownJID: { callOwn }, ownBareJID: callOwn.bare, newSid: { "g1" })
        #expect(await !store.joinGroupCall(in: groupRoom, media: callAudio, nick: "alice"))
        #expect(store.roomsWithoutCallService.isEmpty)
        port.groupCallMixerLookupFails = false
        #expect(try await store.groupCallMixer(for: groupRoom) == BareJID(parsing: "calls.waddle.test"))
        #expect(port.groupCallMixerLookups == [groupRoom, groupRoom])
        store.clear()
    }

    @Test func aJoinWithNoNickSaysItCouldNotConnect() async {
        let f = CallFixture()
        #expect(await !f.store.joinGroupCall(in: groupRoom, media: callAudio, nick: ""))
        guard case .ended(_, .error) = f.store.state else {
            Issue.record("the refused join left \(f.store.state)")
            return
        }
        #expect(f.port.callSends.isEmpty)
        #expect(f.store.lastError == "muc call needs a room jid and a nick")
        f.store.clear()
    }
}
