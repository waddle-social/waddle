import Foundation

/// One contiguous MAM window. Keeping the reducer across pages preserves
/// row identities and lets a mutation resolve when its older target loads.
@MainActor
struct ThreadArchive {
    private var timeline: TimelineStore
    private var archiveIDs: Set<String> = []
    private var cursors: Set<String> = []
    private(set) var olderCursor: String?

    init(account: AccountIdentity) {
        timeline = TimelineStore()
        timeline.account = account
    }

    mutating func ingest(_ page: ArchivePage, before cursor: String?, thread: ThreadKey) -> ThreadHistory? {
        let first = page.first.flatMap { $0.isEmpty ? nil : $0 }
        if !page.isComplete {
            guard let first, cursor == nil || !cursors.contains(first) else { return nil }
        }

        let ids = Set(page.messages.compactMap { message -> String? in
            guard case let .archive(mamID) = message.source else { return nil }
            return mamID
        })
        if cursor == nil, !archiveIDs.isEmpty {
            // Without overlap there may be a gap. A complete fresh window
            // can also tell us that rows have been removed from the archive.
            if archiveIDs.isDisjoint(with: ids) || (page.isComplete && !archiveIDs.isSubset(of: ids)),
               let account = timeline.account {
                self = ThreadArchive(account: account)
            }
        }
        if page.isComplete {
            olderCursor = nil
        } else if cursor != nil || archiveIDs.isEmpty {
            olderCursor = first
        }
        archiveIDs.formUnion(ids)
        if let first { cursors.insert(first) }
        timeline.ingest(contentsOf: page.messages)
        return ThreadHistory.read(from: timeline.timeline(for: .room(thread.room)), thread: thread)
    }
}
