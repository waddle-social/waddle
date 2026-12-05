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

    /// The server's host, only when another account has the same JID and
    /// the tenant alone would not tell them apart.
    public let server: String?

    /// What an account's session is doing, as far as its tile shows.
    public struct Runtime: Equatable, Sendable {
        /// The session's connection, nil when the account has no session.
        public var connection: ConnectionStatus?
        /// A session is on its way.
        public var isRestoring: Bool
        public var isPaused: Bool
        public var unread: Int

        public init(connection: ConnectionStatus? = nil, isRestoring: Bool = false, isPaused: Bool = false, unread: Int = 0) {
            self.connection = connection
            self.isRestoring = isRestoring
            self.isPaused = isPaused
            self.unread = unread
        }
    }

    /// `connection` is the account's session's, nil when it has none.
    public init(
        account: Account, connection: ConnectionStatus?, isPaused: Bool, unread: Int, isSelected: Bool,
        isRestoring: Bool = false, server: String? = nil
    ) {
        id = account.key
        label = account.tenant
        jid = account.jid
        self.unread = unread
        self.isSelected = isSelected
        self.server = server
        status = if account.needsSignIn || connection == .authenticationFailed {
            .needsSignIn
        } else if isPaused {
            .paused
        } else {
            switch connection {
            case .online: .connected
            case .connecting: .connecting
            case nil where isRestoring: .connecting
            default: .offline
            }
        }
    }

    /// A tile per account on the device, in the order they were added.
    public static func tiles(in registry: AccountRegistry, runtime: (AccountKey) -> Runtime) -> [AccountTile] {
        let shown = registry.activeKey
        let jids = Dictionary(grouping: registry.accounts, by: \.jid)
        return registry.accounts.map { account in
            let state = runtime(account.key)
            return AccountTile(
                account: account, connection: state.connection, isPaused: state.isPaused, unread: state.unread,
                isSelected: account.key == shown, isRestoring: state.isRestoring,
                server: (jids[account.jid]?.count ?? 0) > 1 ? account.serverName : nil)
        }
    }
}
