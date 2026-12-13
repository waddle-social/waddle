import Foundation
import Observation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

/// Observation callbacks here run synchronously on the main actor.
final class ObservationFlag: @unchecked Sendable {
    var isSet = false
}

/// What a reader of one room's occupants is told about. A message row
/// reads its author's occupant, and there is a row for every loaded
/// message, so a change in another room must not reach it (#3084).
@MainActor
@Suite("Presence observation")
struct PresenceObservationTests {
    private let lounge = bare("lounge@muc.waddle.test")

    private func enter(_ presence: PresenceStore, _ room: BareJID, nick: String, kind: WirePresence.Kind = .available) {
        presence.apply(WirePresence(from: room.with(resource: nick)!, kind: kind), knownRoom: true)
    }

    /// Whether `change` notifies someone who did `read`.
    private func notifies(_ read: () -> Void, when change: () -> Void) -> Bool {
        let changed = ObservationFlag()
        withObservationTracking(read) { changed.isSet = true }
        change()
        return changed.isSet
    }

    @Test func aChangeInAnotherRoomDoesNotReachARoomsReaders() {
        let presence = PresenceStore(isRoom: { _ in true })
        enter(presence, room, nick: "alice")

        #expect(!notifies({ _ = presence.occupant(named: "alice", in: room) }, when: { enter(presence, lounge, nick: "bob") }))
        #expect(!notifies({ _ = presence.occupants(in: room) }, when: { enter(presence, lounge, nick: "carol") }))
        #expect(presence.occupants(in: lounge).keys.sorted() == ["bob", "carol"])
    }

    @Test func aChangeInTheRoomReachesItsReaders() {
        let presence = PresenceStore(isRoom: { _ in true })

        #expect(notifies({ _ = presence.occupants(in: room) }, when: { enter(presence, room, nick: "alice") }))
        #expect(notifies({ _ = presence.occupant(named: "bob", in: room) }, when: { enter(presence, room, nick: "bob") }))
        #expect(notifies({ _ = presence.occupants(in: room) }, when: { enter(presence, room, nick: "bob", kind: .unavailable) }))
        #expect(presence.occupants(in: room).keys.sorted() == ["alice"])
    }

    @Test func aMessageAuthorOnlyChangesWhenTheirOwnPresenceChanges() {
        let presence = PresenceStore(isRoom: { _ in true })
        let readAlice = { _ = presence.occupant(named: "alice", in: room) }

        #expect(!notifies(readAlice, when: { enter(presence, room, nick: "bob") }))
        #expect(notifies(readAlice, when: { enter(presence, room, nick: "alice") }))
        #expect(!notifies(readAlice, when: { enter(presence, room, nick: "bob", kind: .unavailable) }))
        #expect(notifies(readAlice, when: { enter(presence, room, nick: "alice", kind: .unavailable) }))
        #expect(presence.occupant(named: "alice", in: room) == nil)
    }

    /// Leaving and signing out empty a room for whoever was reading it.
    @Test func leavingARoomAndClearingReachItsReaders() {
        let presence = PresenceStore(isRoom: { _ in true })
        enter(presence, room, nick: "alice")
        #expect(notifies({ _ = presence.occupants(in: room) }, when: { presence.markLeft(room) }))
        #expect(presence.occupants(in: room).isEmpty)

        enter(presence, room, nick: "alice")
        #expect(notifies({ _ = presence.occupant(named: "alice", in: room) }, when: { presence.clear() }))
        #expect(presence.occupant(named: "alice", in: room) == nil)

        // A reader that began after the room was emptied still hears the next occupant.
        #expect(notifies({ _ = presence.occupants(in: room) }, when: { enter(presence, room, nick: "bob") }))
    }

    /// A join that failed leaves the room empty, as it was. Whoever read
    /// it then is still reading it when the next join brings occupants.
    @Test func aReaderOfAnEmptyRoomHearsItsFirstOccupantAfterLeaving() {
        let presence = PresenceStore(isRoom: { _ in true })
        #expect(notifies({ _ = presence.occupants(in: room) }, when: {
            presence.markLeft(room)
            enter(presence, room, nick: "alice")
        }))
        presence.clear()
        #expect(notifies({ _ = presence.occupant(named: "alice", in: room) }, when: {
            presence.clear()
            enter(presence, room, nick: "alice")
        }))
    }
}
