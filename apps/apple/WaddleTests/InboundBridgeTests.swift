import WaddleKit
import XCTest
@testable import Waddle

/// What the Rust core's records become in the app's model.
final class InboundBridgeTests: XCTestCase {
    private func roomPresence(statusCodes: [UInt16], destroyed: Bool) -> WaddlePresence {
        WaddlePresence(
            from: "general@muc.waddle.test/alice", to: "alice@waddle.test/mac", presenceType: "unavailable",
            show: nil, status: nil, hats: [], mucAffiliation: WaddleMucAffiliation.none, mucRole: WaddleMucRole.none,
            mucJid: nil, mucStatusCodes: statusCodes, mucDestroyed: destroyed, vcardAvatar: nil, idleSince: nil,
            errorCondition: nil, errorType: nil, errorText: nil, handRaised: false, muted: false, muji: nil)
    }

    /// A full call and a server at its limit each say so; a fault of the
    /// server does not show its own wording.
    func testARefusedJoinKeepsTheServersReason() {
        for condition in ["forbidden", "resource-constraint"] {
            XCTAssertEqual(
                FFIInbound.groupCallInitiation(failed: WaddleError.Stanza(condition: condition, text: "the call room is full")),
                .refused(.explained("the call room is full")))
            XCTAssertEqual(FFIInbound.groupCallInitiation(failed: WaddleError.Stanza(condition: condition, text: nil)), .failed)
        }
        XCTAssertEqual(FFIInbound.groupCallInitiation(failed: WaddleError.KnockRequired(text: nil)), .refused(.knockRequired))
        for condition in ["service-unavailable", "internal-server-error"] {
            XCTAssertEqual(
                FFIInbound.groupCallInitiation(failed: WaddleError.Stanza(condition: condition, text: "call unavailable; please retry")), .failed)
        }
        XCTAssertEqual(FFIInbound.groupCallInitiation(failed: WaddleError.NotConnected), .failed)
    }

    func testARefusedRaiseSaysWhichKindOnlyForThatCommand() {
        func mapped(_ condition: String, _ node: String) -> Error {
            FFIXmppPort.commandError(WaddleError.Stanza(condition: condition, text: "From the server."), node: node)
        }
        let raise = RoomHostCommand.raiseWaitingRoom.rawValue
        XCTAssertEqual(mapped("not-acceptable", raise) as? RaiseRefusal, .alreadyHigher)
        XCTAssertEqual(mapped("item-not-found", raise) as? RaiseRefusal, .notOffered)
        XCTAssertEqual(mapped("forbidden", raise) as? RoomHostRefusal, RoomHostRefusal(reason: "From the server."))
        XCTAssertTrue(mapped("item-not-found", WaitAnswer.admit.rawValue) is NotWaiting)
        XCTAssertEqual(mapped("item-not-found", RoomHostCommand.lock.rawValue) as? PortError, .rejected)
    }

    /// The core fills `muc` in with a conventional name when it found none.
    func testTheRoomServiceIsTheOneTheServerListed() {
        var services = WaddleAccountServices(
            muc: "rooms.waddle.test", spaces: "spaces.waddle.test", push: nil, community: nil, calls: nil,
            discoveredMuc: "rooms.waddle.test")
        XCTAssertEqual(FFIInbound.roomService(services), BareJID(parsing: "rooms.waddle.test"))
        services.muc = "muc.waddle.test"
        services.discoveredMuc = nil
        XCTAssertNil(FFIInbound.roomService(services))
        services.discoveredMuc = "someone@rooms.waddle.test"
        XCTAssertNil(FFIInbound.roomService(services), "A room or a person is no service")
    }

    func testOnlyItemNotFoundSaysThereIsNoSuchRoom() async throws {
        let found = try await FFIInbound.isFound {}
        XCTAssertTrue(found)
        let missing = try await FFIInbound.isFound { throw WaddleError.Stanza(condition: "item-not-found", text: nil) }
        XCTAssertFalse(missing)
        for (error, expected) in [
            (WaddleError.Stanza(condition: "internal-server-error", text: nil), PortError.rejected),
            (.Timeout, .timeout), (.NotConnected, .notConnected),
        ] {
            do {
                _ = try await FFIInbound.isFound { throw error }
                XCTFail("\(error) is no answer")
            } catch {
                XCTAssertEqual(error as? PortError, expected)
            }
        }
    }

    func testARejectedPresenceUpdateDoesNotEnterTheRoomJoinStream() throws {
        var raw = roomPresence(statusCodes: [], destroyed: false)
        raw.presenceType = "error"
        raw.errorCondition = "not-acceptable"
        raw.mucErrorKind = .update
        XCTAssertNil(FFIInbound.wirePresence(raw))
        raw.mucErrorKind = .join
        XCTAssertEqual(FFIInbound.wirePresence(raw)?.kind, .error(condition: "not-acceptable"))
        raw.mucErrorKind = nil
        XCTAssertEqual(FFIInbound.wirePresence(raw)?.kind, .error(condition: "not-acceptable"))
    }

    /// The server answers a refused call marker with this error alone.
    func testARefusedPresenceUpdateSaysWhetherAKnockHelps() throws {
        func refused(_ change: (inout WaddlePresence) -> Void) -> XmppEvent? {
            var raw = roomPresence(statusCodes: [], destroyed: false)
            raw.presenceType = "error"
            raw.errorCondition = "forbidden"
            raw.mucErrorKind = .update
            change(&raw)
            return FFIInbound.presenceUpdateRefused(raw)
        }
        let room = try XCTUnwrap(BareJID(parsing: "general@muc.waddle.test"))
        for (event, expected) in [
            (refused { $0.errorText = "Wait to be let in."; $0.knockRequired = true }, GroupCallRefusal?.some(.knockRequired)),
            (refused { $0.errorText = "A moderator locked this call." }, .some(.explained("A moderator locked this call."))),
            (refused { $0.errorText = " " }, nil),
        ] {
            guard case .presenceUpdateRefused(room, let refusal)? = event else {
                XCTFail("An update refusal crosses the bridge")
                continue
            }
            XCTAssertEqual(refusal, expected)
        }
        XCTAssertNil(refused { $0.mucErrorKind = .join })
    }

    func testAKnocksAnswerCrossesTheBridge() async throws {
        let waiting = try await FFIInbound.knockAnswer { .waiting(expiresAt: "2027-01-01T12:00:00Z") }
        XCTAssertEqual(waiting, .waiting(until: Date(timeIntervalSince1970: 1_798_804_800)))
        for (condition, expected) in [
            ("item-not-found", KnockRefusal.callEnded), ("not-allowed", .deniedForCall), ("policy-violation", .askedTooOften),
            ("resource-constraint", .tooManyWaiting), ("forbidden", .refused("Locked.")), ("registration-required", .refused("Locked.")), ("service-unavailable", .unanswered),
        ] {
            XCTAssertEqual(FFIInbound.knockRefusal(WaddleError.Stanza(condition: condition, text: "Locked.")), expected)
        }
        XCTAssertEqual(FFIInbound.knockRefusal(WaddleError.Timeout), .unanswered)
    }

    /// XEP-0045 §10.9 Example 205: a destruction may carry no status code,
    /// and is still a room presence that says the room is gone.
    func testARoomsDestructionCrossesTheBridge() throws {
        let presence = try XCTUnwrap(FFIInbound.wirePresence(roomPresence(statusCodes: [], destroyed: true)))
        XCTAssertEqual(presence.kind, .unavailable)
        XCTAssertEqual(presence.occupant?.roomDestroyed, true)
    }

    /// #2606: who may pin, from the room's disco#info.
    func testARoomsPinPermissionCrossesTheBridge() throws {
        func channel(_ permission: WaddlePinPermission?) throws -> Channel {
            try XCTUnwrap(FFIInbound.channel(WaddleChannel(
                id: "general", roomJid: "general@muc.waddle.test", name: "general", description: nil,
                channelType: "text", position: 0, spaceId: "", autojoin: true, hasLeft: false,
                bookmarkName: nil, isGroupDm: false, membersOnly: nil, pinPermission: permission)))
        }
        XCTAssertEqual(try channel(.anyone).pinPermission, .anyone)
        XCTAssertEqual(try channel(.adminsOnly).pinPermission, .adminsOnly)
        XCTAssertNil(try channel(nil).pinPermission)
    }

    /// XEP-0363 §4: a header name may repeat and the order of its values
    /// survives the bridge and the allowlist; newlines are stripped.
    func testRepeatedSlotHeadersKeepTheirOrder() throws {
        let slot = try XCTUnwrap(FFIInbound.uploadSlot(WaddleUploadSlot(
            putUrl: "https://up.waddle.test/put", getUrl: "https://up.waddle.test/get",
            putHeaders: [
                WaddleUploadHeader(name: "Cookie", value: "a=1"),
                WaddleUploadHeader(name: "X-Other", value: "dropped"),
                WaddleUploadHeader(name: "Authorization", value: "Bearer x"),
                WaddleUploadHeader(name: "Cookie", value: "b=\r\n2"),
            ])))
        XCTAssertEqual(slot.headers.count, 4)
        XCTAssertEqual(
            AttachmentPolicy.uploadHeaders(slot.headers),
            [
                UploadHeader(name: "Cookie", value: "a=1"),
                UploadHeader(name: "Authorization", value: "Bearer x"),
                UploadHeader(name: "Cookie", value: "b=2"),
            ])
    }

    /// #2917: the display name the room stamps (XEP-0172) reaches the
    /// occupant, and a typed mention's display name reaches the core.
    func testDisplayNamesCrossTheBridge() throws {
        var raw = roomPresence(statusCodes: [], destroyed: false)
        raw.presenceType = "available"
        raw.mucJid = "alice@waddle.test/mac"
        raw.displayName = "Alice Liddell"
        let presence = try XCTUnwrap(FFIInbound.wirePresence(raw))
        XCTAssertEqual(presence.displayName, "Alice Liddell")
        XCTAssertEqual(presence.occupant?.realJID?.bare, BareJID(parsing: "alice@waddle.test"))

        let alice = try XCTUnwrap(BareJID(parsing: "alice@waddle.test"))
        let directory = FFIOutbound.mentionDirectory(MentionDirectory(
            targets: [MentionDirectory.Target(label: "alice", jid: alice, displayName: "Alice Liddell")], broadcasts: false
        ))
        XCTAssertEqual(directory.targets, [
            WaddleMentionTarget(label: "alice", jid: "alice@waddle.test", displayName: "Alice Liddell"),
        ])
        XCTAssertFalse(directory.broadcasts)
    }

    func testAnOrdinaryLeaveIsNoDestruction() throws {
        let presence = try XCTUnwrap(FFIInbound.wirePresence(roomPresence(statusCodes: [110], destroyed: false)))
        XCTAssertEqual(presence.occupant?.roomDestroyed, false)
        XCTAssertEqual(presence.occupant?.isSelf, true)
    }
}
