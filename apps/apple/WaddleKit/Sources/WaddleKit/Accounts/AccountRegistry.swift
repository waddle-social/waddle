import Foundation

/// Every account on this device and which one the app shows (Android
/// `AccountRegistry`). A value: the app persists `encoded()` and reads it
/// back with `init(data:)`.
public struct AccountRegistry: Equatable, Sendable {
    /// In the order they were added.
    public private(set) var accounts: [Account]
    private var selectedKey: AccountKey?

    public init(accounts: [Account] = [], activeKey: AccountKey? = nil) {
        var seen = Set<AccountKey>()
        self.accounts = accounts.filter { seen.insert($0.key).inserted }
        self.selectedKey = activeKey
    }

    /// The selected account, or the first one when the selection names
    /// none; nil only when there are no accounts.
    public var activeKey: AccountKey? { active?.key }

    public var active: Account? {
        selectedKey.flatMap { self[$0] } ?? accounts.first
    }

    public var isEmpty: Bool { accounts.isEmpty }

    public subscript(key: AccountKey) -> Account? {
        accounts.first { $0.key == key }
    }

    /// Adds `account`, or refreshes the one with its key (keeping when it
    /// was added and clearing `needsSignIn`), and selects it.
    @discardableResult
    public mutating func upsertAndSelect(_ account: Account) -> Account {
        let merged = upsert(account)
        selectedKey = merged.key
        return merged
    }

    /// As `upsertAndSelect`, leaving the shown account as it is.
    @discardableResult
    public mutating func upsert(_ account: Account) -> Account {
        if let index = accounts.firstIndex(where: { $0.key == account.key }) {
            accounts[index].needsSignIn = false
            return accounts[index]
        }
        var added = account
        added.needsSignIn = false
        accounts.append(added)
        return added
    }

    /// Selects `key`; false (and nothing changes) when no account has it.
    @discardableResult
    public mutating func select(_ key: AccountKey) -> Bool {
        guard self[key] != nil else { return false }
        selectedKey = key
        return true
    }

    public mutating func setNeedsSignIn(_ key: AccountKey, _ needsSignIn: Bool) {
        guard let index = accounts.firstIndex(where: { $0.key == key }) else { return }
        accounts[index].needsSignIn = needsSignIn
    }

    /// Drops the account. If it was selected, the first remaining account
    /// is selected instead.
    @discardableResult
    public mutating func remove(_ key: AccountKey) -> Account? {
        guard let index = accounts.firstIndex(where: { $0.key == key }) else { return nil }
        let removed = accounts.remove(at: index)
        if selectedKey == key { selectedKey = accounts.first?.key }
        return removed
    }

    /// The account `target` names, if exactly one does.
    public func resolve(_ target: AccountTarget) -> Account? {
        switch target {
        case let .key(key):
            return self[key]
        case let .origin(origin, jid):
            return self[AccountKey(origin: origin, jid: jid)]
        case let .jid(jid):
            let matches = accounts.filter { $0.jid == jid }
            return matches.count == 1 ? matches.first : nil
        }
    }

    // MARK: - Persistence

    private struct Stored: Codable {
        var version: Int
        var accounts: [Account]
        var activeKey: AccountKey?

        init(version: Int, accounts: [Account], activeKey: AccountKey?) {
            self.version = version
            self.accounts = accounts
            self.activeKey = activeKey
        }

        /// One unreadable entry drops only itself, not every account.
        init(from decoder: any Decoder) throws {
            let container = try decoder.container(keyedBy: CodingKeys.self)
            version = try container.decode(Int.self, forKey: .version)
            accounts = try container.decode([Lossy].self, forKey: .accounts).compactMap(\.account)
            activeKey = try? container.decodeIfPresent(AccountKey.self, forKey: .activeKey)
        }
    }

    private struct Lossy: Decodable {
        let account: Account?

        init(from decoder: any Decoder) throws {
            account = try? Account(from: decoder)
        }
    }

    private static let version = 1

    /// The registry `encoded()` wrote. Unreadable or unknown data is an
    /// empty registry, never a crash.
    public init(data: Data?) {
        guard let data,
              let stored = try? JSONDecoder().decode(Stored.self, from: data),
              stored.version == Self.version
        else {
            self.init()
            return
        }
        self.init(accounts: stored.accounts, activeKey: stored.activeKey)
    }

    public func encoded() -> Data {
        let stored = Stored(version: Self.version, accounts: accounts, activeKey: activeKey)
        return (try? JSONEncoder().encode(stored)) ?? Data()
    }
}
