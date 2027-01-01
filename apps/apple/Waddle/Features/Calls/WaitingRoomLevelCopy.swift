import WaddleKit

extension WaitingRoomLevel {
    var title: String {
        switch self {
        case .off: "Off"
        case .outsiders: "Outsiders"
        case .everyone: "Everyone"
        }
    }

    /// Who waits and who walks in.
    var hint: String {
        switch self {
        case .off: "Only guests wait. Everyone else walks in."
        case .outsiders:
            "Guests and people from other servers wait. Everyone on this room’s own server walks in, and so do the room’s members."
        case .everyone: "Everyone waits, guests included. Only the room’s moderators walk in."
        }
    }
}
