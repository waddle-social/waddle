import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

private let waddle = URL(string: "https://xmpp.waddle.social")!
private let rawkodeChat = URL(string: "https://rawkode.chat")!

private func account(_ origin: URL, _ jid: String, at seconds: TimeInterval = 0) -> Account {
    Account(origin: origin, jid: bare(jid), addedAt: date(seconds))
}

@Suite("Account keys")
struct AccountKeyTests {
    /// The same digest Android's `accountKey` takes, so every client names
    /// an account alike.
    @Test func matchesTheSharedDerivation() {
        #expect(AccountKey(origin: URL(string: "https://a.example")!, jid: bare("ann@a.example")).rawValue == "5c6a9bfd18444c71")
        #expect(AccountKey(origin: waddle, jid: bare("rawkode@waddle.social")).rawValue == "225f378776118382")
    }

    @Test func dependsOnBothTheOriginAndTheJID() {
        let key = AccountKey(origin: waddle, jid: bare("rawkode@waddle.social"))
        #expect(key == AccountKey(origin: waddle, jid: bare("RAWKODE@waddle.social")))
        #expect(key != AccountKey(origin: rawkodeChat, jid: bare("rawkode@waddle.social")))
        #expect(key != AccountKey(origin: waddle, jid: bare("david@waddle.social")))
    }

    @Test func onlySixteenLowercaseHexDigitsParse() {
        #expect(AccountKey(rawValue: "225f378776118382") != nil)
        #expect(AccountKey(rawValue: "225F378776118382") == nil)
        #expect(AccountKey(rawValue: "225f37877611838") == nil)
        #expect(AccountKey(rawValue: "225f37877611838g") == nil)
        #expect(AccountKey(rawValue: "../../etc/passwd") == nil)
    }
}

@Suite("Account registry")
struct AccountRegistryTests {
    /// A sign-in that finishes during a call must not take the call's
    /// account off the screen.
    @Test func anAccountCanBeAddedWithoutBeingShown() {
        var registry = AccountRegistry()
        let first = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social"))
        let second = registry.upsert(account(rawkodeChat, "rawkode@rawkode.chat"))
        #expect(registry.accounts.map(\.key) == [first.key, second.key])
        #expect(registry.activeKey == first.key)
    }

    @Test func addingAnAccountAgainClearsItsNeedToSignIn() {
        var registry = AccountRegistry()
        let first = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social", at: 5))
        registry.setNeedsSignIn(first.key, true)
        let again = registry.upsert(account(waddle, "rawkode@waddle.social", at: 9))
        #expect(again.needsSignIn == false)
        #expect(again.addedAt == date(5))
        #expect(registry.accounts.count == 1)
    }

    @Test func theSameJIDOnTwoServersIsTwoAccounts() {
        var registry = AccountRegistry()
        let home = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social"))
        let elsewhere = registry.upsertAndSelect(account(rawkodeChat, "rawkode@waddle.social"))
        #expect(registry.accounts.map(\.key) == [home.key, elsewhere.key])
        #expect(registry.activeKey == elsewhere.key)
    }

    @Test func signingInAgainRefreshesInPlace() {
        var registry = AccountRegistry()
        let first = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social", at: 1))
        registry.upsertAndSelect(account(rawkodeChat, "rawkode@rawkode.chat", at: 2))
        registry.setNeedsSignIn(first.key, true)
        #expect(registry[first.key]?.needsSignIn == true)

        let again = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social", at: 3))
        #expect(registry.accounts.count == 2)
        #expect(registry.accounts.first?.key == first.key)
        #expect(again.addedAt == date(1))
        #expect(again.needsSignIn == false)
        #expect(registry.activeKey == first.key)
    }

    @Test func selectingAnUnknownKeyChangesNothing() {
        var registry = AccountRegistry()
        let only = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social"))
        let selected = registry.select(AccountKey(origin: rawkodeChat, jid: bare("rawkode@rawkode.chat")))
        #expect(!selected)
        #expect(registry.activeKey == only.key)
    }

    @Test func removingTheActiveAccountSelectsTheFirstRemaining() {
        var registry = AccountRegistry()
        let a = registry.upsertAndSelect(account(waddle, "a@waddle.social"))
        let b = registry.upsertAndSelect(account(rawkodeChat, "b@rawkode.chat"))
        let c = registry.upsertAndSelect(account(waddle, "c@waddle.social"))
        let removed = registry.remove(c.key)
        #expect(removed?.key == c.key)
        #expect(registry.activeKey == a.key)
        let removedAgain = registry.remove(c.key)
        #expect(removedAgain == nil)
        registry.select(b.key)
        registry.remove(a.key)
        #expect(registry.activeKey == b.key)
        registry.remove(b.key)
        #expect(registry.isEmpty)
        #expect(registry.active == nil)
    }

    @Test func aSelectionThatNamesNoAccountFallsBackToTheFirst() {
        let a = account(waddle, "a@waddle.social")
        let stranger = AccountKey(origin: rawkodeChat, jid: bare("z@rawkode.chat"))
        let registry = AccountRegistry(accounts: [a, a], activeKey: stranger)
        #expect(registry.accounts.count == 1)
        #expect(registry.activeKey == a.key)
    }

    @Test func targetsResolveOnlyToTheOneAccountTheyName() {
        var registry = AccountRegistry()
        let home = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social"))
        let mirror = registry.upsertAndSelect(account(rawkodeChat, "rawkode@waddle.social"))
        let chat = registry.upsertAndSelect(account(rawkodeChat, "rawkode@rawkode.chat"))

        #expect(registry.resolve(.key(home.key)) == home)
        #expect(registry.resolve(.origin(rawkodeChat, bare("rawkode@waddle.social"))) == mirror)
        #expect(registry.resolve(.jid(bare("rawkode@rawkode.chat"))) == chat)
        // A JID alone that two servers serve is ambiguous: never guess.
        #expect(registry.resolve(.jid(bare("rawkode@waddle.social"))) == nil)
        #expect(registry.resolve(.jid(bare("nobody@waddle.social"))) == nil)
        #expect(registry.resolve(.origin(waddle, bare("rawkode@rawkode.chat"))) == nil)
    }

    @Test func persistsAndReadsBack() {
        var registry = AccountRegistry()
        let a = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social", at: 10))
        registry.upsertAndSelect(account(URL(string: "http://localhost:8080")!, "dev@localhost", at: 20))
        registry.setNeedsSignIn(a.key, true)
        registry.select(a.key)

        let restored = AccountRegistry(data: registry.encoded())
        #expect(restored == registry)
        #expect(restored.activeKey == a.key)
        #expect(restored[a.key]?.needsSignIn == true)
        #expect(restored.accounts.last?.serverName == "localhost:8080")
    }

    @Test func unreadableDataIsAnEmptyRegistry() {
        #expect(AccountRegistry(data: nil).isEmpty)
        #expect(AccountRegistry(data: Data("{not json".utf8)).isEmpty)
        #expect(AccountRegistry(data: Data(#"{"version":99,"accounts":[]}"#.utf8)).isEmpty)
    }

    /// One damaged entry must not sign every other account out.
    @Test func anUnreadableEntryDropsOnlyItself() throws {
        var registry = AccountRegistry()
        let good = registry.upsertAndSelect(account(waddle, "rawkode@waddle.social"))
        var json = try #require(String(data: registry.encoded(), encoding: .utf8))
        json = json.replacingOccurrences(of: #""accounts":["#, with: #""accounts":[{"origin":"https://x.test","jid":"a@b@c","addedAt":0},"#)
        let restored = AccountRegistry(data: Data(json.utf8))
        #expect(restored.accounts.map(\.key) == [good.key])
        #expect(restored.activeKey == good.key)
    }

    /// The key is derived, never trusted from storage.
    @Test func aStoredAccountKeepsItsDerivedKey() throws {
        let stored = #"{"version":1,"accounts":[{"origin":"https://xmpp.waddle.social","jid":"rawkode@waddle.social","addedAt":0,"key":"0000000000000000"}]}"#
        let restored = AccountRegistry(data: Data(stored.utf8))
        #expect(restored.accounts.first?.key.rawValue == "225f378776118382")
    }
}

@MainActor
@Suite("Account outboxes")
struct AccountOutboxTests {
    private func supportDirectory() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("waddle-account-outbox-\(UUID().uuidString)", isDirectory: true)
    }

    private func entry(_ clientID: String) -> PersistedOutbound {
        PersistedOutbound(
            message: OutboundMessage(clientID: clientID, conversation: bobConversation, body: "hi", options: OutboundOptions()),
            createdAt: date(1),
            state: .pending
        )
    }

    @Test func eachAccountHasItsOwnFile() {
        let base = URL(fileURLWithPath: "/support", isDirectory: true)
        let home = account(waddle, "rawkode@waddle.social")
        let mirror = account(rawkodeChat, "rawkode@waddle.social")
        #expect(FileOutboxStore.url(for: home.key, in: base).path == "/support/Waddle/Outbox/accounts/225f378776118382.json")
        #expect(FileOutboxStore.url(for: home.key, in: base) != FileOutboxStore.url(for: mirror.key, in: base))
    }

    /// Unsent messages from before accounts move to the first account with
    /// their JID, and only once.
    @Test func theLegacyOutboxMovesToTheFirstAccountWithItsJID() throws {
        let base = supportDirectory()
        defer { try? FileManager.default.removeItem(at: base) }
        let home = account(waddle, "rawkode@waddle.social")
        let legacy = FileOutboxStore(url: FileOutboxStore.legacyURL(for: home.jid, in: base))
        try legacy.save([entry("before-accounts")])

        let adopted = FileOutboxStore.store(for: home, in: base)
        #expect(try adopted.load() == [entry("before-accounts")])
        #expect(!FileManager.default.fileExists(atPath: legacy.url.path))

        let mirror = FileOutboxStore.store(for: account(rawkodeChat, "rawkode@waddle.social"), in: base)
        #expect(try mirror.load().isEmpty)
    }

    @Test func anAccountsOwnOutboxIsNeverReplaced() throws {
        let base = supportDirectory()
        defer { try? FileManager.default.removeItem(at: base) }
        let home = account(waddle, "rawkode@waddle.social")
        try FileOutboxStore.store(for: home, in: base).save([entry("current")])
        let legacy = FileOutboxStore(url: FileOutboxStore.legacyURL(for: home.jid, in: base))
        try legacy.save([entry("stale")])

        #expect(try FileOutboxStore.store(for: home, in: base).load() == [entry("current")])
        #expect(FileManager.default.fileExists(atPath: legacy.url.path))
    }
    @Test func removingAStoredAccountKeepsTheOtherAccountsOutboxes() throws {
        let base = supportDirectory()
        defer { try? FileManager.default.removeItem(at: base) }
        let home = account(waddle, "rawkode@waddle.social")
        let mirror = account(rawkodeChat, "rawkode@waddle.social")
        let homeStore = FileOutboxStore(url: FileOutboxStore.url(for: home.key, in: base))
        let mirrorStore = FileOutboxStore(url: FileOutboxStore.url(for: mirror.key, in: base))
        let legacy = FileOutboxStore(url: FileOutboxStore.legacyURL(for: home.jid, in: base))
        try homeStore.save([entry("home")])
        try mirrorStore.save([entry("mirror")])
        try legacy.save([entry("legacy")])

        FileOutboxStore.remove(for: home, in: base, includingLegacy: false)
        #expect(try homeStore.load().isEmpty)
        #expect(try mirrorStore.load() == [entry("mirror")])
        #expect(try legacy.load() == [entry("legacy")])

        FileOutboxStore.remove(for: mirror, in: base, includingLegacy: true)
        #expect(try mirrorStore.load().isEmpty)
        #expect(try legacy.load().isEmpty)
    }

}
