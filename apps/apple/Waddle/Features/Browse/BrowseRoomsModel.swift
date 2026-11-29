import Observation
import WaddleKit

/// Opens rooms and joins huddles from Browse rooms.
@MainActor
@Observable
final class BrowseRoomsModel {
    private let opening = BrowseRoomOpening()
    var joining: BareJID? { opening.joining }
    private(set) var failure: String?

    func pageDidDisappear() {
        opening.pageDidDisappear()
    }

    func joinCall(in room: BareJID, using session: SessionCoordinator) async {
        failure = nil
        if await session.joinLiveRoomCall(in: room) == .unavailable {
            failure = CallEndReason.error.summary
        }
    }

    func open(_ room: BareJID, using session: SessionCoordinator, navigation: NavigationModel) async {
        do {
            let destination = try await opening.open(room, using: session, isStillBrowsing: {
                navigation.sheet == nil && navigation.tab == .home && navigation.homePath.last == .browseRooms
                    && navigation.splitSection == .browseRooms && navigation.selection == nil
            }, willRejoin: {
                failure = nil
            })
            if let destination {
                navigation.open(destination, returningTo: .browseRooms)
            }
        } catch RoomRejoinError.roomIsGone {
            failure = "That room no longer exists."
        } catch {
            failure = ActionErrorCopy.message(for: error, fallback: "Couldn't join the room. Try again.")
        }
    }
}
