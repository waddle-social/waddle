import Foundation

/// What ingesting one stanza did to the timeline.
public enum TimelineIngestResult: Equatable, Sendable {
    /// A new content row was inserted.
    case inserted(TimelineItem)
    /// The stanza duplicated an existing row (XEP-0198 replay, MAM refetch,
    /// MUC reflection of a local echo).
    case duplicate
    /// The stanza mutated (or was parked to mutate) another row.
    case mutation
    /// The stanza carries nothing the timeline renders.
    case ignored
}

/// Per-conversation ordered timelines.
///
/// - Room rows dedupe first on the room-assigned XEP-0359 id, then the
///   room archive's MAM UID. Authored ids only join rows stamped with the
///   same real author; a nick can change hands. Direct rows retain
///   sender-scoped dedupe.
/// - Rows sort by wire timestamp, then insertion order. Live stanzas carry
///   no timestamp and sort after all timestamped history.
/// - Mutations apply latest-wins per kind. Room and direct feeds place
///   unstamped mutations at the wire time already seen. Thread archives
///   put unstamped live mutations after stamped records. Mutations that
///   arrive before their target (backwards MAM paging loads a reaction
///   before its message) are parked and applied on insert. The thread
///   archive retains all of its pending mutations until the window changes.
/// - Live inserts into a conversation without readers trim the oldest rows
///   to `maxItemsPerConversation`. Archive pages merge without eviction.
///   A trim that drops archived rows reports the oldest archived row left
///   so paging can refetch what was dropped.
@MainActor
public final class TimelineStore {
    public var account: AccountIdentity?
    /// Names an author whose message carries no stamped display name.
    var names: DisplayNameStore?
    /// Called after a live insert trimmed archived rows, with the MAM id of
    /// the oldest archived row still loaded, or nil when none is. (A live
    /// row's stanza-id is no cursor: live rows sort after all archived
    /// ones, so one can be older than archived rows that were trimmed.)
    var onArchiveTrimmed: (@MainActor (ConversationID, String?) -> Void)?
    /// Whether someone is reading the conversation's rows. A live insert
    /// never trims those: the rows dropped could be the ones on screen.
    var isRetained: (@MainActor (ConversationID) -> Bool)?
    var archivedThreadReplies: ((ThreadKey) -> [TimelineItem])?

    private let maxItemsPerConversation: Int
    private let maxPendingMutations: Int?
    private let usesArchivePresentationIDs: Bool
    private let performanceSignposts: PerformanceSignposts
    private var timelines: [ConversationID: ConversationTimeline] = [:]
    private var entries: [ConversationID: [Entry]] = [:]
    private var parked: [ConversationID: [RankedMutation]] = [:]
    private var newestWireDate: [ConversationID: Date] = [:]
    private var unverifiedThreadReplies: [ThreadKey: RoomThreadReplyIDs] = [:]
    private var confirmedRoomOriginals: [ThreadKey: RoomThreadReplyIDs] = [:]
    private var residentThreadEvidence: [ConversationID: [String: ResidentThreadEvidence]] = [:]
    private var insertionCounter: Int64 = 0
    private var firstArchiveOrder: Int64 = 0
    /// Conversations a batch changed, published when it ends; nil outside
    /// a batch.
    private var conversationsChangedInBatch: Set<ConversationID>?
    private var batchDuplicateKeys: [ConversationID: Set<DuplicateKey>] = [:]
    /// New rows can share one merge until a reader needs the resident entries.
    private var pendingBatchEntries: [ConversationID: [Entry]] = [:]
    private var conversationsWithUnorderedDates: Set<ConversationID> = []

    public init(
        maxItemsPerConversation: Int = 500, maxPendingMutations: Int = 200,
        performanceSignposts: PerformanceSignposts = PerformanceSignposts()
    ) {
        self.maxItemsPerConversation = maxItemsPerConversation
        self.maxPendingMutations = maxPendingMutations
        self.performanceSignposts = performanceSignposts
        usesArchivePresentationIDs = false
    }

    init(threadArchiveFor account: AccountIdentity) {
        self.account = account
        maxItemsPerConversation = .max
        maxPendingMutations = nil
        usesArchivePresentationIDs = true
        performanceSignposts = PerformanceSignposts()
    }

    /// The observable timeline for `conversation`, created on first use.
    public func timeline(for conversation: ConversationID) -> ConversationTimeline {
        if let existing = timelines[conversation] {
            return existing
        }
        let created = ConversationTimeline(conversation: conversation)
        timelines[conversation] = created
        return created
    }

    /// Routes and ingests a live or archived stanza.
    @discardableResult
    public func ingest(_ message: WireMessage, receivedAt: Date = Date()) -> TimelineIngestResult {
        guard let account,
              let route = account.route(message)
        else { return .ignored }
        return ingest(message, route: route, receivedAt: receivedAt)
    }

    /// Ingests a batch of messages, such as an archive page, as one change:
    /// each conversation it touches publishes once, not once per message.
    /// The timeline and the results are the same as ingesting the messages
    /// one by one.
    @discardableResult
    public func ingest(contentsOf messages: [WireMessage], receivedAt: Date = Date()) -> [TimelineIngestResult] {
        ingest(contentsOf: messages, receivedAt: receivedAt, onMutation: { _, _ in })
    }

    func ingest(
        contentsOf messages: [WireMessage], receivedAt: Date = Date(),
        onMutation: (ConversationID, RankedMutation) -> Void
    ) -> [TimelineIngestResult] {
        assert(conversationsChangedInBatch == nil, "batches do not nest")
        conversationsChangedInBatch = []
        let results = messages.map { message -> TimelineIngestResult in
            guard let route = account?.route(message) else { return .ignored }
            return ingest(message, route: route, receivedAt: receivedAt) { onMutation(route.conversation, $0) }
        }
        // Deferred rows are flushed by their own key, so none is stranded
        // if the set of changed conversations was reset meanwhile.
        let changed = (conversationsChangedInBatch ?? []).union(pendingBatchEntries.keys)
        for conversation in changed {
            flushPendingBatchEntries(in: conversation)
        }
        conversationsChangedInBatch = nil
        batchDuplicateKeys.removeAll()
        for conversation in changed {
            publish(conversation)
        }
        return results
    }

    /// Gives a backwards page ranks preceding the retained window, while
    /// preserving the server's order within the page.
    func prependArchive(contentsOf messages: [WireMessage]) {
        let previousOrder = insertionCounter
        firstArchiveOrder -= Int64(messages.count)
        insertionCounter = firstArchiveOrder
        ingest(contentsOf: messages)
        insertionCounter = previousOrder
    }

    /// Ingests a stanza whose route is already known.
    @discardableResult
    public func ingest(_ message: WireMessage, route: MessageRoute, receivedAt: Date = Date()) -> TimelineIngestResult {
        ingest(message, route: route, receivedAt: receivedAt, onMutation: { _ in })
    }

    func ingest(
        _ message: WireMessage, route: MessageRoute, receivedAt: Date = Date(), onMutation: (RankedMutation) -> Void
    ) -> TimelineIngestResult {
        let conversation = route.conversation
        // In a conversation of two a notice that something was pinned is
        // never a row, though it has a body: live it changes the pins, and
        // the list is read whole when the conversation opens. A room's
        // notice in its history stays a row, as on web.
        if message.pinEvent != nil, !conversation.isRoom { return .ignored }
        let message = named(message, isMine: route.isMine, in: conversation)
        if let mutation = MessageMutation.of(message, isMine: route.isMine) {
            let roomStanzaID = conversation.isRoom ? message.identity.stanzaID(assignedBy: conversation.jid) : nil
            let ranked = rankMutation(
                mutation, in: conversation, timestamp: message.timestamp, live: message.isLive,
                roomStanzaID: roomStanzaID, archiveUID: message.archiveUID
            )
            apply(ranked, in: conversation)
            onMutation(ranked.forThread)
            return .mutation
        }
        // An archived XEP-0424 tombstone may carry no body; it still takes
        // (or marks) its row so history shows the deletion.
        guard let body = message.body ?? (message.isRetracted ? "" : nil),
              let id = primaryID(of: message, in: conversation)
        else {
            return .ignored
        }
        let item = TimelineItem(
            id: id,
            presentationID: presentationID(of: message, in: conversation),
            conversation: conversation,
            isMine: route.isMine,
            message: message,
            body: ReplyFallback.strip(body, range: message.reply?.fallback),
            receivedAt: receivedAt
        )
        let tombstone: Tombstone? = message.isRetracted ? .retracted : nil
        return insert(item, tombstone: tombstone, isLocalEcho: false)
    }

    private func presentationID(of message: WireMessage, in conversation: ConversationID) -> String {
        if usesArchivePresentationIDs, case let .archive(uid) = message.source, !uid.isEmpty {
            // A refreshed thread archive can rebuild the reducer while the row stays visible.
            return "\(conversation.jid)\u{0}\(uid)"
        }
        return UUID().uuidString
    }

    /// Inserts the optimistic row for an own send. The id must be the
    /// client stanza id the send stamps as both `@id` and XEP-0359
    /// `<origin-id/>`, so the reflection or archive copy supersedes it.
    public func insertLocalEcho(_ message: WireMessage, in conversation: ConversationID, receivedAt: Date = Date()) {
        guard let body = message.body, let id = message.identity.originID else { return }
        let message = named(message, isMine: true, in: conversation)
        let item = TimelineItem(
            id: id,
            conversation: conversation,
            isMine: true,
            message: message,
            body: ReplyFallback.strip(body, range: message.reply?.fallback),
            isLocalEcho: true,
            receivedAt: receivedAt
        )
        _ = insert(item, tombstone: nil, isLocalEcho: true)
    }

    /// The message with its author's display name, when it carries none
    /// and one is known for the author's real JID: ours, the peer in 1:1,
    /// or the real JID a room vouched for.
    private func named(_ message: WireMessage, isMine: Bool, in conversation: ConversationID) -> WireMessage {
        guard message.senderDisplayName == nil, let names else { return message }
        let author = isMine ? account?.jid : (conversation.isRoom ? message.authorRealJID : message.from?.bare)
        guard let author, let name = names.displayName(of: author) else { return message }
        var named = message
        named.senderDisplayName = name
        return named
    }

    /// Only the local row needs the provisional card after a live send.
    /// Once a server copy arrives its stamped metadata takes precedence.
    func setLinkPreviewOnLocalEcho(of message: OutboundMessage, preview: LinkPreview?) {
        let conversation = message.conversation
        flushPendingBatchEntries(in: conversation)
        guard let index = entries[conversation]?.firstIndex(where: { $0.isLocalEcho && $0.item.id == message.clientID })
        else { return }
        let previews = preview.map { [$0] } ?? []
        guard entries[conversation]?[index].item.message.linkPreviews != previews else { return }
        entries[conversation]?[index].item.message.linkPreviews = previews
        publish(conversation)
    }

    /// Removes a local echo that never went out (a failed send the user
    /// discards or retries under a new id).
    public func removeLocalEcho(id: String, in conversation: ConversationID) {
        flushPendingBatchEntries(in: conversation)
        guard let index = entries[conversation]?.firstIndex(where: { $0.isLocalEcho && $0.item.id == id })
        else { return }
        entries[conversation]?.remove(at: index)
        publish(conversation)
    }

    /// Applies one of the account's own mutations optimistically. A 1:1
    /// mutation is never reflected back to the sending client; a room
    /// reflection re-applies idempotently. Same checks as wire mutations.
    public func applyLocalMutation(_ mutation: MessageMutation, in conversation: ConversationID) {
        apply(rankMutation(mutation, in: conversation, timestamp: nil, live: true), in: conversation)
    }

    public func clear() {
        entries.removeAll()
        pendingBatchEntries.removeAll()
        conversationsWithUnorderedDates.removeAll()
        parked.removeAll()
        newestWireDate.removeAll()
        unverifiedThreadReplies.removeAll()
        confirmedRoomOriginals.removeAll()
        residentThreadEvidence.removeAll()
        insertionCounter = 0
        firstArchiveOrder = 0
        for timeline in timelines.values {
            timeline.publish([])
        }
    }

    /// Preserve identities across an observation gap. Until a replacement
    /// page corroborates them, their room copies cannot fill the thread.
    func unverifyThreadReplies(_ replies: [TimelineItem], in thread: ThreadKey) {
        guard !replies.isEmpty else { return }
        let conversation = ConversationID.room(thread.room)
        let roomRows = timeline(for: conversation).items.filter { $0.wireContainingThreadID == thread.threadID }
        var newlyUnverified = RoomThreadReplyIDs()
        for (index, reply) in replies.enumerated() {
            let twin = ThreadHistory.roomMatch(for: reply, at: index, in: roomRows, among: replies).map { roomRows[$0] }
            let stanzaID = reply.roomStanzaID ?? twin?.roomStanzaID
            let aliases = stanzaID == nil && reply.roomAuthoredMatch(in: replies) == index ? reply.roomAuthorAliases : nil
            newlyUnverified.insert(
                stanzaID: stanzaID, archiveUID: reply.roomArchiveUID, aliases: aliases
            )
        }
        unverifiedThreadReplies[thread, default: RoomThreadReplyIDs()].formUnion(newlyUnverified)
        if var confirmed = confirmedRoomOriginals[thread] {
            confirmed.subtract(newlyUnverified)
            confirmedRoomOriginals[thread] = confirmed.isEmpty ? nil : confirmed
        }
        publish(conversation)
    }

    func threadHistoryChanged(for thread: ThreadKey) {
        if unverifiedThreadReplies[thread] != nil { publish(.room(thread.room)) }
    }

    /// Keep only archive rows that replace a resident room copy. Keeping the
    /// reduced entry lets subsequent mutations use the same rank rules.
    func retainThreadReplacements(from archive: TimelineStore, replies: [TimelineItem], in thread: ThreadKey) {
        let conversation = ConversationID.room(thread.room)
        let room = timeline(for: conversation)
        let matches = room.archiveMatches(for: thread.threadID, replies: replies)
        guard !matches.isEmpty else { return }
        archive.flushPendingBatchEntries(in: conversation)
        let archiveEntries = Dictionary(uniqueKeysWithValues: (archive.entries[conversation] ?? []).map {
            ($0.item.presentationID, $0)
        })
        for (index, reply) in matches {
            let row = room.items[index]
            guard var replacement = archiveEntries[reply.presentationID] else { continue }
            if replacement.item.roomStanzaID == nil, let roomID = row.roomStanzaID {
                replacement.item.message.identity.stanzaIDs.append(StanzaID(id: roomID, by: thread.room))
            }
            residentThreadEvidence[conversation, default: [:]][row.presentationID, default: .init(threadID: thread.threadID)]
                .replacement = replacement
        }
    }

    /// Room pages can corroborate the original without covering a later
    /// correction. Keep both facts so either page can arrive first.
    func revalidateRoomThreadReplies(_ records: [WireMessage], in room: BareJID) {
        for (threadID, replies) in Dictionary(grouping: records, by: \.thread) {
            guard let threadID else { continue }
            let thread = ThreadKey(room: room, threadID: threadID)
            guard var confirmed = unverifiedThreadReplies[thread] else { continue }
            var missing = confirmed
            missing.subtract(replies, in: room)
            confirmed.subtract(missing)
            if !confirmed.isEmpty { confirmedRoomOriginals[thread, default: .init()].formUnion(confirmed) }
        }
        publish(.room(room))
    }

    func invalidateThreadEvidence(in room: BareJID?) {
        let confirmed = confirmedRoomOriginals.keys.filter { room == nil || $0.room == room }
        var affected = Set(confirmed.map { ConversationID.room($0.room) })
        for thread in confirmed { confirmedRoomOriginals[thread] = nil }
        for conversation in residentThreadEvidence.keys where room == nil || conversation.jid == room {
            residentThreadEvidence[conversation] = nil
            affected.insert(conversation)
        }
        for conversation in affected { publish(conversation) }
        // A pre-gap unstamped mutation has no wire time to compare against
        // history observed after the gap.
        for conversation in parked.keys where conversation.isRoom && (room == nil || conversation.jid == room) {
            guard var mutations = parked[conversation] else { continue }
            for index in mutations.indices where mutations[index].threadDate == nil {
                mutations[index].canReplayInThread = false
            }
            parked[conversation] = mutations
        }
    }

    // MARK: - Insert

    /// A room row is keyed by the room-assigned stanza id; the core's
    /// primary stanza id is merely the first `<stanza-id/>` in the stanza,
    /// which an occupant can inject.
    private func primaryID(of message: WireMessage, in conversation: ConversationID) -> String? {
        if conversation.isRoom, let roomID = message.identity.stanzaID(assignedBy: conversation.jid) {
            return roomID
        }
        let identity = message.identity
        if conversation.isRoom {
            // Never a stanza id another authority assigned: an occupant can
            // put any id there. An archive row falls back to its MAM id.
            if let authored = identity.originID ?? identity.messageID {
                return authored
            }
            if case let .archive(mamID) = message.source {
                return mamID
            }
            return nil
        }
        if let primary = identity.primary {
            return primary
        }
        if case let .archive(mamID) = message.source {
            return mamID
        }
        return nil
    }

    private func insert(_ item: TimelineItem, tombstone: Tombstone?, isLocalEcho: Bool) -> TimelineIngestResult {
        let conversation = item.conversation
        let inBatch = conversationsChangedInBatch != nil
        let keys = inBatch ? duplicateKeys(of: item, archiveUID: item.roomArchiveUID) : []
        recordWireDate(item.timestamp, in: conversation)
        if !inBatch || mightMatchDuplicate(keys, in: conversation) {
            flushPendingBatchEntries(in: conversation)
            if let index = duplicateIndex(of: item, in: entries[conversation] ?? []) {
                updateDuplicate(at: index, with: item, tombstone: tombstone, isLocalEcho: isLocalEcho)
                return .duplicate
            }
        }

        var entry = Entry(
            item: item,
            sortDate: item.timestamp,
            order: nextOrder(),
            mutations: MutationState(tombstone: tombstone),
            isLocalEcho: isLocalEcho,
            isArchived: item.message.source != .live,
            roomArchiveUID: item.roomArchiveUID
        )
        entry = drainParked(into: entry, conversation: conversation)
        recordUnorderedDate(of: entry)
        if inBatch {
            batchDuplicateKeys[conversation, default: []].formUnion(keys)
            if canDeferInsert(of: entry) {
                pendingBatchEntries[conversation, default: []].append(entry)
                publish(conversation)
                return .inserted(enriched(entry, among: []))
            }
        }

        flushPendingBatchEntries(in: conversation)
        var list = entries.removeValue(forKey: conversation) ?? []
        let position = insertionPosition(of: entry, in: list)
        list.insert(entry, at: position)
        var trimmedArchive = false
        if !entry.isArchived, !hasReader(conversation) {
            let overflow = list.count - maxItemsPerConversation
            if overflow > 0 {
                trimmedArchive = list.prefix(overflow).contains(where: \.isArchived)
                list.removeFirst(overflow)
            }
        }
        entries[conversation] = list
        publish(conversation)
        if trimmedArchive {
            onArchiveTrimmed?(conversation, list.lazy.compactMap(\.archiveID).first)
        }
        return .inserted(enriched(entry, among: list))
    }

    private func updateDuplicate(at index: Int, with item: TimelineItem, tombstone: Tombstone?, isLocalEcho: Bool) {
        let conversation = item.conversation
        guard let existing = entries[conversation]?[index] else { return }
        var updated = superseding(existing, with: item, isLocalEcho: isLocalEcho)
        if existing.roomArchiveUID == nil, let uid = item.roomArchiveUID {
            // Keep the first UID even if this copy changes no rendered fields.
            var learned = updated ?? existing
            learned.roomArchiveUID = uid
            updated = learned
        }
        if let tombstone, (updated ?? existing).mutations.tombstone == nil {
            // An archive tombstone for a row loaded before it was retracted.
            var marked = updated ?? existing
            marked.mutations.tombstone = tombstone
            updated = marked
        }
        guard let updated else { return }
        let replaced = drainParked(into: updated, conversation: conversation)
        recordUnorderedDate(of: replaced)
        entries[conversation]?[index] = replaced
        entries[conversation]?.sort(by: Entry.precedes)
        if conversationsChangedInBatch != nil {
            batchDuplicateKeys[conversation, default: []].formUnion(
                duplicateKeys(of: replaced.item, archiveUID: replaced.roomArchiveUID)
            )
        }
        publish(conversation)
    }

    private func recordUnorderedDate(of entry: Entry) {
        if entry.sortDate?.timeIntervalSinceReferenceDate.isNaN == true {
            conversationsWithUnorderedDates.insert(entry.item.conversation)
        }
    }

    private func insertionPosition(of entry: Entry, in list: [Entry]) -> Int {
        if let last = list.last, !Entry.precedes(entry, last) { return list.endIndex }
        // A NaN date makes the ordering predicate nonmonotone.
        if conversationsWithUnorderedDates.contains(entry.item.conversation) {
            return list.lastIndex { !Entry.precedes(entry, $0) }.map { $0 + 1 } ?? list.startIndex
        }
        var lower = list.startIndex
        var upper = list.endIndex
        while lower < upper {
            let middle = lower + (upper - lower) / 2
            if Entry.precedes(entry, list[middle]) {
                upper = middle
            } else {
                lower = middle + 1
            }
        }
        return lower
    }

    private func canDeferInsert(of entry: Entry) -> Bool {
        let conversation = entry.item.conversation
        guard !conversationsWithUnorderedDates.contains(conversation) else { return false }
        // An unverified thread reply's insert result can depend on its neighbors.
        if conversation.isRoom, let threadID = entry.item.wireContainingThreadID,
           unverifiedThreadReplies[ThreadKey(room: conversation.jid, threadID: threadID)] != nil {
            return false
        }
        let pending = pendingBatchEntries[conversation]?.count ?? 0
        return entry.isArchived || hasReader(conversation)
            || (entries[conversation]?.count ?? 0) + pending < maxItemsPerConversation
    }

    private func hasReader(_ conversation: ConversationID) -> Bool {
        isRetained?(conversation) == true
    }

    private func flushPendingBatchEntries(in conversation: ConversationID) {
        guard var pending = pendingBatchEntries.removeValue(forKey: conversation) else { return }
        pending.sort(by: Entry.precedes)
        guard var list = entries.removeValue(forKey: conversation), !list.isEmpty else {
            entries[conversation] = pending
            return
        }
        if !Entry.precedes(pending[0], list[list.count - 1]) {
            list.append(contentsOf: pending)
        } else if Entry.precedes(pending[pending.count - 1], list[0]) {
            list.insert(contentsOf: pending, at: 0)
        } else {
            var merged: [Entry] = []
            merged.reserveCapacity(list.count + pending.count)
            var index = list.startIndex
            for row in pending {
                while index < list.endIndex, !Entry.precedes(row, list[index]) {
                    merged.append(list[index])
                    index += 1
                }
                merged.append(row)
            }
            merged.append(contentsOf: list[index...])
            list = merged
        }
        entries[conversation] = list
    }

    /// Decides whether a duplicate replaces the stored row. Returns nil to
    /// keep the stored row unchanged. Applied mutations survive every swap.
    private func superseding(_ existing: Entry, with incoming: TimelineItem, isLocalEcho: Bool) -> Entry? {
        if isLocalEcho {
            return nil
        }
        let incomingIsLive = incoming.message.source == .live
        // A wire copy replaces the local echo: it carries the room-assigned
        // stanza id that reactions, replies and pins need.
        // A live copy replaces its archived twin: the live payload is richer.
        if existing.isLocalEcho || (incomingIsLive && existing.isArchived) {
            var replaced = existing
            let timestamp = incoming.timestamp ?? existing.item.timestamp
            var message = incoming.message
            message.timestamp = timestamp
            if incoming.roomStanzaID == nil, let roomID = existing.item.roomStanzaID {
                message.identity.stanzaIDs.append(StanzaID(id: roomID, by: incoming.conversation.jid))
            }
            // A stamp is never replaced by a later copy's, and a missing one
            // is filled only from a room-vouched archive twin.
            message.authorRealJID = existing.item.message.authorRealJID
                ?? vouchedStamp(of: incoming, for: existing.item)
            replaced.item = TimelineItem(
                id: existing.item.id,
                presentationID: existing.item.presentationID,
                conversation: incoming.conversation,
                isMine: incoming.isMine,
                message: message,
                body: incoming.body,
                receivedAt: existing.item.receivedAt
            )
            replaced.sortDate = timestamp
            replaced.isLocalEcho = false
            replaced.isArchived = !incomingIsLive && existing.isArchived
            return replaced
        }
        // Otherwise the stored row stays, but adopts what only the other
        // copy has: the server timestamp of a timestampless live row (so it
        // sorts correctly), and an author stamp it lacks (a delayed live row
        // gets none; its archive twin may name the author). An existing
        // stamp is never replaced.
        var replaced = existing
        var changed = false
        if existing.item.roomStanzaID == nil, let roomID = incoming.roomStanzaID {
            // A verified author alias can join the live row to its canonical
            // archive twin; keep that identity for future unstamped replays.
            replaced.item.message.identity.stanzaIDs.append(StanzaID(id: roomID, by: incoming.conversation.jid))
            changed = true
        }
        if existing.item.timestamp == nil, let timestamp = incoming.timestamp {
            replaced.item.message.timestamp = timestamp
            replaced.sortDate = timestamp
            changed = true
        }
        if existing.item.message.authorRealJID == nil, let author = vouchedStamp(of: incoming, for: existing.item) {
            replaced.item.message.authorRealJID = author
            changed = true
        }
        return changed ? replaced : nil
    }

    /// The author stamp a stored row may take from its twin: only an
    /// archive copy carrying the row's own room-assigned stanza id. Rows
    /// also merge on authored ids when both copies have verified stamps;
    /// authored ids alone never vouch for a missing stamp.
    private func vouchedStamp(of incoming: TimelineItem, for existing: TimelineItem) -> BareJID? {
        guard incoming.message.source != .live,
              let roomID = existing.roomStanzaID,
              incoming.roomStanzaID == roomID
        else { return nil }
        return incoming.message.authorRealJID
    }

    // MARK: - Mutations

    private func rankMutation(
        _ mutation: MessageMutation, in conversation: ConversationID, timestamp: Date?, live: Bool,
        roomStanzaID: String? = nil, archiveUID: String? = nil
    ) -> RankedMutation {
        recordWireDate(timestamp, in: conversation)
        let threadDate = timestamp ?? (live ? nil : .distantPast)
        let date = usesArchivePresentationIDs ? threadDate : timestamp ?? newestWireDate[conversation] ?? .distantPast
        return RankedMutation(
            mutation: mutation, rank: Rank(date: date, order: nextOrder()), threadDate: threadDate,
            roomStanzaID: roomStanzaID, archiveUID: archiveUID
        )
    }

    /// A mutation can arrive before the thread loads its target, even if
    /// the room already applied it to an unverified copy.
    func threadMutations(in thread: ThreadKey) -> [RankedMutation] {
        let conversation = ConversationID.room(thread.room)
        let resident = residentThreadEvidence[conversation]?.values
            .filter { $0.threadID == thread.threadID }.flatMap(\.mutations) ?? []
        let unloaded = (parked[conversation] ?? []).filter(\.canReplayInThread).map(\.forThread)
        return resident + unloaded
    }

    func recordResidentThreadMutation(_ ranked: RankedMutation, in conversation: ConversationID) {
        guard !unverifiedThreadReplies.isEmpty else { return }
        flushPendingBatchEntries(in: conversation)
        guard let list = entries[conversation],
              let index = resolveTarget(in: list, mutation: ranked.mutation, isGroupchat: true),
              let threadID = list[index].item.wireContainingThreadID else { return }
        let thread = ThreadKey(room: conversation.jid, threadID: threadID)
        guard unverifiedThreadReplies[thread]?.contains(list[index], among: list) == true else { return }
        let id = list[index].item.presentationID
        var evidence = residentThreadEvidence[conversation]?[id] ?? ResidentThreadEvidence(threadID: threadID)
        guard !evidence.mutations.contains(where: { $0.isSameRecord(as: ranked) }) else { return }
        evidence.mutations.append(ranked)
        if let replacement = evidence.replacement {
            evidence.replacement = replacement.applying(ranked, conversation: conversation)
        }
        residentThreadEvidence[conversation, default: [:]][id] = evidence
        if evidence.replacement != nil { publish(conversation) }
    }

    @discardableResult
    func apply(_ ranked: RankedMutation, in conversation: ConversationID, parkIfUnloaded: Bool = true) -> Bool {
        flushPendingBatchEntries(in: conversation)
        let mutation = ranked.mutation
        let target = resolveTarget(in: entries[conversation] ?? [], mutation: mutation, isGroupchat: conversation.isRoom)
        if !parkIfUnloaded, target == nil { return false }
        guard let index = target, let existing = entries[conversation]?[index], mutationReady(existing, mutation) else {
            var queue = parked[conversation] ?? []
            queue.append(ranked)
            if let maxPendingMutations, queue.count > maxPendingMutations {
                queue.removeFirst(queue.count - maxPendingMutations)
            }
            parked[conversation] = queue
            return true
        }
        var updated = existing.applying(ranked, conversation: conversation)
        guard updated != existing else { return false }
        if case .correction = mutation {
            updated = drainParked(into: updated, conversation: conversation)
        }
        entries[conversation]?[index] = updated
        publish(conversation, changedAt: index)
        return true
    }

    /// Room rows resolve only through the room-assigned stanza id, except
    /// XEP-0308 corrections, which name the author's own `@id`. In 1:1 the
    /// primary id wins and an alias resolves only when exactly one row
    /// claims it. Author-scoped mutations only consider the author's rows,
    /// so a colliding row from someone else neither receives the mutation
    /// nor makes the real target ambiguous.
    private func resolveTarget(in list: [Entry], mutation: MessageMutation, isGroupchat: Bool) -> Int? {
        if isGroupchat {
            let matches = list.indices.filter { mutationTargets(list[$0].item, mutation) }
            return matches.count == 1 ? matches[0] : nil
        }
        let primary = list.indices.filter { list[$0].item.id == mutation.targetID && isEligible(list[$0].item, for: mutation) }
        if primary.count == 1 { return primary[0] }
        if primary.count > 1 { return nil }
        let aliases = list.indices.filter { mutationTargets(list[$0].item, mutation) }
        return aliases.count == 1 ? aliases[0] : nil
    }

    private func isEligible(_ item: TimelineItem, for mutation: MessageMutation) -> Bool {
        !mutation.isSenderScoped || isSameAuthor(mutation.from, item.from, isGroupchat: item.conversation.isRoom)
    }

    /// Whether `mutation` points at `item` under the id rules above.
    func mutationTargets(_ item: TimelineItem, _ mutation: MessageMutation) -> Bool {
        guard isEligible(item, for: mutation) else { return false }
        let target = mutation.targetID
        if item.conversation.isRoom {
            if case .correction = mutation {
                return item.identity.messageID == target || item.identity.originID == target
            }
            if case let .safetyScores(_, _, fastening) = mutation {
                return item.roomStanzaID == fastening.targetStanzaID
                    && item.identity.originID == fastening.targetOriginID
                    && item.conversation.jid == fastening.targetStanzaBy
            }
            if case .callEnded = mutation {
                // The fastening names the id the room itself gave its announcement.
                return item.callAnchor != nil && item.identity.originID == target
            }
            return item.roomStanzaID == target
        }
        return item.id == target || item.identity.all.contains(target)
    }

    private func mutationReady(_ entry: Entry, _ mutation: MessageMutation) -> Bool {
        guard mutationTargets(entry.item, mutation) else { return false }
        if case let .safetyScores(_, _, fastening) = mutation {
            let revision = entry.mutations.correction?.sourceRevisionID ?? entry.item.roomStanzaID
            return revision == fastening.sourceRevisionID
        }
        return true
    }

    /// A collision still needs the exact matcher to resolve priority and ambiguity.
    private func mightMatchDuplicate(_ keys: [DuplicateKey], in conversation: ConversationID) -> Bool {
        if batchDuplicateKeys[conversation] == nil {
            var resident: Set<DuplicateKey> = []
            for entry in entries[conversation] ?? [] {
                resident.formUnion(duplicateKeys(of: entry.item, archiveUID: entry.roomArchiveUID))
            }
            batchDuplicateKeys[conversation] = resident
        }
        return batchDuplicateKeys[conversation]?.isDisjoint(with: keys) == false
    }

    private func duplicateKeys(of item: TimelineItem, archiveUID: String?) -> [DuplicateKey] {
        if item.conversation.isRoom {
            var keys: [DuplicateKey] = []
            if let id = item.roomStanzaID { keys.append(.roomStanza(id)) }
            if let archiveUID { keys.append(.roomArchive(archiveUID)) }
            if let alias = item.roomAuthorAliases {
                keys.append(contentsOf: alias.ids.lazy.map { DuplicateKey.roomAlias(alias.author, $0) })
            }
            return keys
        }
        guard let sender = senderKey(item.from, isGroupchat: false) else { return [] }
        var keys: [DuplicateKey] = [.directRow(sender, item.id)]
        keys.append(contentsOf: item.identity.uniqueWireIDs.lazy.map { DuplicateKey.directWire(sender, $0) })
        return keys
    }

    private func duplicateIndex(of incoming: TimelineItem, in list: [Entry]) -> Int? {
        if !incoming.conversation.isRoom {
            guard let sender = senderKey(incoming.from, isGroupchat: false) else { return nil }
            return list.firstIndex {
                senderKey($0.item.from, isGroupchat: false) == sender
                    && ($0.item.id == incoming.id || !$0.item.identity.uniqueWireIDs.isDisjoint(with: incoming.identity.uniqueWireIDs))
            }
        }
        // The room assigns this identity independently of occupant nick or
        // sender-chosen aliases. Resolve it before considering those aliases.
        let items = list.lazy.map(\.item)
        if let index = incoming.roomStanzaMatch(in: items) {
            return index
        }
        if let uid = incoming.roomArchiveUID {
            let matches = list.indices.filter { list[$0].roomArchiveUID == uid }
            if !matches.isEmpty {
                guard matches.count == 1 else { return nil }
                let index = matches[0]
                if let roomID = incoming.roomStanzaID,
                   let existingRoomID = list[index].item.roomStanzaID,
                   roomID != existingRoomID { return nil }
                return index
            }
        }
        return incoming.roomAuthoredMatch(in: items)
    }

    private func drainParked(into entry: Entry, conversation: ConversationID) -> Entry {
        guard var queue = parked[conversation] else { return entry }
        let matching = queue.filter { mutationReady(entry, $0.mutation) }
        guard !matching.isEmpty else { return entry }
        queue.removeAll { mutationReady(entry, $0.mutation) }
        parked[conversation] = queue.isEmpty ? nil : queue
        let applied = matching
            .sorted(by: RankedMutation.precedes)
            .reduce(entry) { $0.applying($1, conversation: conversation) }
        return parked[conversation] == nil ? applied : drainParked(into: applied, conversation: conversation)
    }

    // MARK: - Publishing

    /// Publishes `conversation`'s rows. `changedAt` names the one entry
    /// that changed when nothing else did: no entry was added, removed or
    /// moved, and no evidence about threads changed. A change to an
    /// entry's mutations leaves how every other entry is shown as it was,
    /// so that row is then published alone when the timeline can take it.
    private func publish(_ conversation: ConversationID, changedAt index: Int? = nil) {
        if conversationsChangedInBatch != nil {
            conversationsChangedInBatch?.insert(conversation)
            return
        }
        performanceSignposts.withInterval(.timelinePublish) {
            let list = entries[conversation] ?? []
            if let index, residentThreadEvidence[conversation] == nil,
               timeline(for: conversation).publishAlone(enriched(list[index], among: list), at: index) {
                return
            }
            let items = list.map { enriched($0, among: list) }
            var retained: [String: TimelineItem] = [:]
            if let evidence = residentThreadEvidence[conversation] {
                let resident = Set(items.lazy.filter { $0.threadCopySuppression?.prefersArchiveCopy(isEdited: true) == true }
                    .map(\.presentationID))
                let remaining = evidence.filter { resident.contains($0.key) }
                residentThreadEvidence[conversation] = remaining.isEmpty ? nil : remaining
                retained = remaining.compactMapValues {
                    $0.replacement.map { enriched($0, among: [], applyThreadSuppression: false) }
                }
            }
            timeline(for: conversation).publish(items, retainedReplies: retained) { threadID in
                archivedThreadReplies?(ThreadKey(room: conversation.jid, threadID: threadID)) ?? []
            }
        }
    }

    private func enriched(_ entry: Entry, among list: [Entry], applyThreadSuppression: Bool = true) -> TimelineItem {
        var item = entry.item
        let state = entry.mutations
        item.isLocalEcho = entry.isLocalEcho
        if let correction = state.correction {
            item.body = correction.body
            item.isEdited = true
            item.mediaCorrection = correction.mediaCorrection
            item.message.markupSpans = correction.markupSpans
            item.message.references = correction.references
            item.message.broadcastSpans = correction.broadcastSpans
            item.message.linkPreviews = correction.linkPreviews
            // Offsets now follow the correction's wire body, whose fallback
            // (if any) replaces the original's.
            item.message.reply = item.message.reply.map {
                WireMessage.ReplyTarget(id: $0.id, author: $0.author, fallback: correction.replyFallback)
            }
            if !correction.sharedFiles.isEmpty {
                item.message.sharedFiles = correction.sharedFiles
            }
        }
        item.tombstone = state.tombstone
        if applyThreadSuppression, item.conversation.isRoom, let threadID = item.wireContainingThreadID {
            let key = ThreadKey(room: item.conversation.jid, threadID: threadID)
            if unverifiedThreadReplies[key]?.contains(entry, among: list) == true {
                item.threadCopySuppression = confirmedRoomOriginals[key]?.contains(entry, among: list) == true
                    ? .roomOriginalConfirmed : .unverified
            }
        }
        item.reactions = aggregate(state.reactionsBySender, isGroupchat: item.conversation.isRoom)
        // Scores annotate content; a removed message shows none.
        item.safetyScores = item.tombstone == nil ? state.safetyScores : nil
        item.callEnded = state.callEnded
        return item
    }

    private func aggregate(_ bySender: [String: SenderReactions], isGroupchat: Bool) -> [ReactionGroup] {
        struct Accumulated {
            var count = 0
            var includesMine = false
            var reactors: [String] = []
            var firstRank: Rank
        }
        var groups: [String: Accumulated] = [:]
        var order: [String] = []
        for sender in bySender.values.sorted(by: { $0.rank < $1.rank }) {
            for emoji in sender.emojis {
                if groups[emoji] == nil {
                    groups[emoji] = Accumulated(firstRank: sender.rank)
                    order.append(emoji)
                }
                groups[emoji]!.count += 1
                groups[emoji]!.includesMine = groups[emoji]!.includesMine || sender.isMine
                groups[emoji]!.reactors.append(sender.displayName)
            }
        }
        return order.compactMap { emoji in
            guard let group = groups[emoji], group.count > 0 else { return nil }
            return ReactionGroup(
                emoji: emoji,
                count: group.count,
                includesMine: group.includesMine,
                reactors: group.reactors
            )
        }
    }

    // MARK: - Helpers

    private func nextOrder() -> Int64 {
        insertionCounter += 1
        return insertionCounter
    }

    /// A thread page can advance the room's wire clock without adding rows.
    func recordWireDate(_ date: Date?, in conversation: ConversationID) {
        guard let date, newestWireDate[conversation].map({ date > $0 }) ?? true else { return }
        newestWireDate[conversation] = date
    }

    private func senderKey(_ from: JID?, isGroupchat: Bool) -> String? {
        guard let from else { return nil }
        return isGroupchat ? from.description : from.bare.description
    }
}

// MARK: - Entry state

private enum DuplicateKey: Hashable {
    case roomStanza(String)
    case roomArchive(String)
    case roomAlias(BareJID, String)
    case directRow(String, String)
    case directWire(String, String)
}

private struct Rank: Comparable, Hashable {
    let date: Date?
    let order: Int64

    static func < (lhs: Rank, rhs: Rank) -> Bool {
        if lhs.date != rhs.date { return TimelineItem.wireDatePrecedes(lhs.date, rhs.date) }
        return lhs.order < rhs.order
    }
}

struct RankedMutation: Hashable {
    let mutation: MessageMutation
    fileprivate var rank: Rank
    fileprivate let threadDate: Date?
    fileprivate var canReplayInThread = true
    let roomStanzaID: String?
    let archiveUID: String?

    fileprivate var forThread: Self {
        var result = self
        result.rank = Rank(date: threadDate, order: rank.order)
        return result
    }

    static func precedes(_ lhs: Self, _ rhs: Self) -> Bool { lhs.rank < rhs.rank }

    func isSameRecord(as other: Self) -> Bool {
        self == other || (roomStanzaID != nil && roomStanzaID == other.roomStanzaID)
            || (archiveUID != nil && archiveUID == other.archiveUID)
    }
}

private struct SenderReactions: Hashable {
    let emojis: [String]
    let isMine: Bool
    let displayName: String
    let rank: Rank
}

private struct MutationState: Hashable {
    var reactionsBySender: [String: SenderReactions] = [:]
    var correction: CorrectedContent?
    var correctionRank: Rank?
    var tombstone: Tombstone?
    var safetyScores: SafetyScores?
    var safetyScoresRank: Rank?
    var safetyScoresRevisionID: String?
    var callEnded: CallThreadEnded?
    var callEndedRank: Rank?
}

private struct ResidentThreadEvidence {
    let threadID: String
    var replacement: Entry?
    var mutations: [RankedMutation] = []
}

/// Room-assigned identities only. A MAM UID cannot join conflicting stanza IDs.
private struct RoomThreadReplyIDs {
    private var stanzaIDs: Set<String> = []
    private var archiveStanzaIDs: [String: String?] = [:]
    private var aliasesByUID: [String: RoomReplyAuthorAliases] = [:]

    var isEmpty: Bool { stanzaIDs.isEmpty && archiveStanzaIDs.isEmpty }

    mutating func insert(stanzaID: String?, archiveUID: String?, aliases: RoomReplyAuthorAliases? = nil) {
        if let stanzaID { stanzaIDs.insert(stanzaID) }
        if let archiveUID, (archiveStanzaIDs[archiveUID] ?? nil) == nil {
            archiveStanzaIDs.updateValue(stanzaID, forKey: archiveUID)
            aliasesByUID[archiveUID] = aliases
        }
    }

    mutating func formUnion(_ other: Self) {
        stanzaIDs.formUnion(other.stanzaIDs)
        for (uid, stanzaID) in other.archiveStanzaIDs {
            insert(stanzaID: stanzaID, archiveUID: uid, aliases: other.aliasesByUID[uid])
        }
    }

    mutating func subtract(_ other: Self) {
        stanzaIDs.subtract(other.stanzaIDs)
        for uid in other.archiveStanzaIDs.keys { removeArchive(uid) }
    }

    mutating func subtract(_ records: [WireMessage], in room: BareJID) {
        let confirmed = Set(records.compactMap { $0.identity.stanzaID(assignedBy: room) })
        stanzaIDs.subtract(confirmed)
        for (uid, stanzaID) in archiveStanzaIDs where stanzaID.map(confirmed.contains) == true {
            removeArchive(uid)
        }
        for record in records {
            guard let uid = record.archiveUID, let previous = archiveStanzaIDs[uid] else { continue }
            if let previous, let current = record.identity.stanzaID(assignedBy: room), previous != current { continue }
            removeArchive(uid)
            if let previous { stanzaIDs.remove(previous) }
        }
    }

    private mutating func removeArchive(_ uid: String) {
        archiveStanzaIDs[uid] = nil
        aliasesByUID[uid] = nil
    }

    func contains(_ entry: Entry, among list: [Entry]) -> Bool {
        let roomID = entry.item.roomStanzaID
        if let roomID, stanzaIDs.contains(roomID) { return true }
        if let uid = entry.roomArchiveUID, let archivedRoomID = archiveStanzaIDs[uid] {
            return roomID == nil || archivedRoomID == nil || roomID == archivedRoomID
        }
        guard !aliasesByUID.isEmpty, let author = entry.item.roomAuthorAliases else { return false }
        let matchingAliases = aliasesByUID.values.lazy.filter { $0.overlaps(author) }.prefix(2)
        guard matchingAliases.count == 1, let alias = matchingAliases.first else { return false }
        return list.lazy.filter {
            $0.item.wireContainingThreadID == entry.item.wireContainingThreadID
                && $0.item.roomAuthorAliases.map(alias.overlaps) == true
        }.prefix(2).count == 1
    }
}

private struct Entry: Hashable {
    var item: TimelineItem
    var sortDate: Date?
    let order: Int64
    var mutations: MutationState
    var isLocalEcho: Bool
    var isArchived: Bool
    /// Retained dedupe identity; independent of the current paging source.
    var roomArchiveUID: String?

    var archiveID: String? {
        guard case let .archive(mamID) = item.message.source else { return nil }
        return mamID
    }

    /// Timestamped rows first by time; timestampless (live) rows are the
    /// newest; insertion order breaks ties.
    static func precedes(_ lhs: Entry, _ rhs: Entry) -> Bool {
        if lhs.sortDate != rhs.sortDate { return TimelineItem.wireDatePrecedes(lhs.sortDate, rhs.sortDate) }
        return lhs.order < rhs.order
    }

    func applying(_ ranked: RankedMutation, conversation: ConversationID) -> Entry {
        var next = self
        let isGroupchat = conversation.isRoom
        switch ranked.mutation {
        case let .reaction(_, from, senderKey, isMine, emojis, senderName):
            if let existing = mutations.reactionsBySender[senderKey], existing.rank > ranked.rank {
                return self
            }
            var unique: [String] = []
            for emoji in emojis where !unique.contains(emoji) {
                unique.append(emoji)
            }
            // An empty set keeps the sender entry so the clear retains its
            // rank; deleting it would let an older replay resurrect it.
            next.mutations.reactionsBySender[senderKey] = SenderReactions(
                emojis: unique,
                isMine: isMine,
                displayName: senderName
                    ?? (isGroupchat ? (from.resource ?? from.bare.description) : (from.bare.localpart ?? from.bare.domain)),
                rank: ranked.rank
            )
        case let .correction(_, from, content):
            guard mutations.tombstone == nil,
                  isSameAuthor(from, item.from, isGroupchat: isGroupchat)
            else { return self }
            if let current = mutations.correctionRank, current > ranked.rank {
                return self
            }
            next.mutations.correction = content
            next.mutations.correctionRank = ranked.rank
            if next.mutations.safetyScoresRevisionID != content.sourceRevisionID {
                next.mutations.safetyScores = nil
                next.mutations.safetyScoresRank = nil
                next.mutations.safetyScoresRevisionID = nil
            }
        case let .retraction(_, from):
            guard mutations.tombstone == nil,
                  isSameAuthor(from, item.from, isGroupchat: isGroupchat)
            else { return self }
            next.mutations.tombstone = .retracted
        case let .moderation(_, from, moderatedBy, reason):
            // XEP-0425: only the room itself (bare room JID, no occupant
            // resource) may moderate; an occupant claiming it is a spoof.
            guard mutations.tombstone == nil,
                  from.resource == nil,
                  from.bare == conversation.jid
            else { return self }
            next.mutations.tombstone = .moderated(by: moderatedBy, reason: reason)
        case let .safetyScores(_, from, fastening):
            // Only the room itself (bare room JID) judges its messages; an
            // occupant claiming to is a spoof. XEP-0422: the newest
            // fastening replaces the previous one, a clear included.
            guard from.resource == nil, from.bare == conversation.jid,
                  fastening.targetStanzaBy == conversation.jid,
                  (mutations.correction?.sourceRevisionID ?? item.roomStanzaID) == fastening.sourceRevisionID,
                  mutations.tombstone == nil else { return self }
            if let current = mutations.safetyScoresRank, current > ranked.rank {
                return self
            }
            next.mutations.safetyScores = fastening.scores
            next.mutations.safetyScoresRank = ranked.rank
            next.mutations.safetyScoresRevisionID = fastening.sourceRevisionID
        case let .callEnded(_, from, ended):
            // Only the room (its bare JID) announces a call and its end; an
            // occupant claiming either is a spoof.
            guard from.resource == nil, from.bare == conversation.jid, item.callAnchor != nil else { return self }
            if let current = mutations.callEndedRank, current > ranked.rank {
                return self
            }
            next.mutations.callEnded = ended
            next.mutations.callEndedRank = ranked.rank
        }
        return next
    }
}
