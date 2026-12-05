import Foundation

/// What an account's row says about its connection (Android's account
/// sheet, the web's account rail).
public enum AccountStatus: Hashable, Sendable {
    case connected
    case connecting
    case offline
    /// Signed in, but over the live-account cap: not connected until shown.
    case paused
    case needsSignIn

    public var title: String {
        switch self {
        case .connected: "Connected"
        case .connecting: "Connecting"
        case .offline: "Offline"
        case .paused: "Paused"
        case .needsSignIn: "Sign in again"
        }
    }
}

/// One account in a switcher (Android's and the web's `AccountTile`).
public struct AccountTile: Identifiable, Hashable, Sendable {
    public let id: AccountKey
    /// The account's tenant.
    public let label: String
    public let jid: BareJID
    public let status: AccountStatus
    public let unread: Int
    public let isSelected: Bool

    /// `connection` is the account's session's, nil when it has none.
    public init(account: Account, connection: ConnectionStatus?, isPaused: Bool, unread: Int, isSelected: Bool) {
        id = account.key
        label = account.tenant
        jid = account.jid
        self.unread = unread
        self.isSelected = isSelected
        status = if account.needsSignIn || connection == .authenticationFailed {
            .needsSignIn
        } else if isPaused {
            .paused
        } else {
            switch connection {
            case .online: .connected
            case .connecting: .connecting
            default: .offline
            }
        }
    }
}
