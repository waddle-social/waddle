/// Why a meeting's room was not shown, or its call not joined.
public enum MeetingProblem: Equatable, Sendable {
    /// A members-only room the account is not a member of.
    case notInvited
    case needsPassword
    /// Banned, or refused for any other reason the room gives.
    case refused
    /// Deleted: the account was told so.
    case roomIsGone
    /// The server shows the account no such room. On purpose it does not
    /// say whether there is one.
    case notFoundOrNotInvited
    /// An event can name any room; only this server's are entered.
    case onAnotherServer
    case groupChat
    /// The account left the room; only the person rejoins it.
    case leftRoom
    /// On a call already, on this account or another.
    case inAnotherCall
    case noCalls
    case failed

    public var message: String {
        switch self {
        case .notInvited: "You're not invited to this meeting's room. The organiser can add you."
        case .needsPassword: "This meeting's room needs a password. Open it in a browser to enter it."
        case .refused: "You don't have access to this meeting's room."
        case .roomIsGone: "This meeting's room no longer exists."
        case .notFoundOrNotInvited: "This room doesn't exist, or you haven't been invited. The organiser can add you."
        case .onAnotherServer: "This meeting's room is on another server. It can't be opened from here."
        case .groupChat: "This meeting's room is a group chat. Open it from your DMs."
        case .leftRoom: "You left this meeting's room. Rejoin it from Browse rooms first."
        case .inAnotherCall: "You're already in a call. Leave it to join this meeting."
        case .noCalls: "Calls aren't available in this meeting's room."
        case .failed: "Couldn't open the room. Check your connection and try again."
        }
    }
}
