import Foundation

/// Where our knock on a room's call stands, as the room says
/// (`server/docs/specs/call-admission.md`).
public enum KnockStatus: Hashable, Sendable {
    /// A moderator has yet to answer; the knock runs out then.
    case waiting(until: Date)
    /// We can join. Also the answer when nothing held us.
    case admitted
    case denied
    /// Nobody answered in time.
    case expired
    /// We have no knock in this call.
    case none
}

/// Why a question about a knock got no answer.
public enum KnockRefusal: Error, Hashable, Sendable {
    /// The room has no live call.
    case callEnded
    /// Turned away too often: no more knocks in this call.
    case deniedForCall
    case askedTooOften
    case tooManyWaiting
    /// Locked or removed, in the room's own words.
    case refused(String?)
    /// The room is not ready, or the question or its answer was lost.
    case unanswered
}

/// A room turned down our place in its call before the call began.
public enum GroupCallRefusal: Hashable, Sendable {
    /// Its waiting room holds us: a knock can lift that.
    case knockRequired
    case explained(String)
}

/// A room call that holds us until a moderator lets us in.
public struct HeldCall: Hashable, Sendable {
    public let room: BareJID
    public let media: CallMedia

    public init(room: BareJID, media: CallMedia) {
        self.room = room
        self.media = media
    }
}
