import Foundation

extension FileOutboxStore {
    /// The account's outbox at `Application Support/Waddle/Outbox/accounts/<key>.json`,
    /// or nil when the platform has no Application Support directory. The
    /// outbox a build without accounts kept for the account's JID moves
    /// here the first time, so unsent messages survive the upgrade.
    public static func applicationSupport(for account: Account) -> FileOutboxStore? {
        guard let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else {
            return nil
        }
        return store(for: account, in: base)
    }

    /// Removes an account's outbox even when it has no live session.
    /// A legacy file only belongs to the account when no other account on
    /// the device has that JID.
    public static func removeApplicationSupport(for account: Account, includingLegacy: Bool) {
        guard let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else { return }
        remove(for: account, in: base, includingLegacy: includingLegacy)
    }

    static func remove(for account: Account, in applicationSupport: URL, includingLegacy: Bool) {
        FileOutboxStore(url: url(for: account.key, in: applicationSupport)).remove()
        if includingLegacy {
            FileOutboxStore(url: legacyURL(for: account.jid, in: applicationSupport)).remove()
        }
    }

    static func store(for account: Account, in applicationSupport: URL) -> FileOutboxStore {
        let destination = url(for: account.key, in: applicationSupport)
        adoptLegacyFile(at: legacyURL(for: account.jid, in: applicationSupport), into: destination)
        return FileOutboxStore(url: destination)
    }

    nonisolated static func url(for account: AccountKey, in applicationSupport: URL) -> URL {
        outboxDirectory(in: applicationSupport)
            .appendingPathComponent("accounts", isDirectory: true)
            .appendingPathComponent(account.rawValue)
            .appendingPathExtension("json")
    }

    /// Where a build without accounts kept a JID's outbox.
    nonisolated static func legacyURL(for account: BareJID, in applicationSupport: URL) -> URL {
        outboxDirectory(in: applicationSupport)
            .appendingPathComponent(fileKey(for: account))
            .appendingPathExtension("json")
    }

    /// Moves `legacy` to `url` unless `url` already has an outbox. The
    /// legacy file is keyed by JID only, so the first account with that
    /// JID takes it and no other account sees it again.
    nonisolated static func adoptLegacyFile(at legacy: URL, into url: URL) {
        let files = FileManager.default
        guard files.fileExists(atPath: legacy.path), !files.fileExists(atPath: url.path) else { return }
        do {
            try files.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try files.moveItem(at: legacy, to: url)
        } catch {
            OutboxLog.error("Could not move the outbox to its account: \(error)")
        }
    }

    private nonisolated static func outboxDirectory(in applicationSupport: URL) -> URL {
        applicationSupport
            .appendingPathComponent("Waddle", isDirectory: true)
            .appendingPathComponent("Outbox", isDirectory: true)
    }

    /// A reversible, filesystem-safe key: `[a-z0-9.-]` pass through and
    /// every other UTF-8 byte (including `_`) becomes `_` plus two hex
    /// digits, so distinct JIDs never shared a legacy file.
    nonisolated static func fileKey(for account: BareJID) -> String {
        var key = ""
        for byte in account.description.utf8 {
            if isSafe(byte) {
                key.unicodeScalars.append(Unicode.Scalar(byte))
            } else {
                key += (byte < 0x10 ? "_0" : "_") + String(byte, radix: 16)
            }
        }
        return key
    }

    private nonisolated static func isSafe(_ byte: UInt8) -> Bool {
        switch byte {
        case UInt8(ascii: "a")...UInt8(ascii: "z"), UInt8(ascii: "0")...UInt8(ascii: "9"), UInt8(ascii: "."), UInt8(ascii: "-"):
            return true
        default:
            return false
        }
    }
}
