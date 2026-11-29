import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Room thread paging")
struct ThreadPagingTests {
    private let thread = ThreadKey(room: room, threadID: "root")

    @Test func pagesFromTheArchiveCursorUntilComplete() async throws {
        let (session, port) = online()
        let latest = page((6...55).map(reply), first: "archive-6")
        let older = page([root()] + (1...5).map(reply), complete: true)
        port.threadHistoryResponse = { _, cursor in cursor == nil ? latest : older }

        await session.loadThreadHistory(thread)
        let previous = try #require(session.threadHistory.history(for: thread)?.replies.first)
        await session.loadOlderThreadHistory(thread)
        await session.loadOlderThreadHistory(thread)

        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-6"])
        #expect(port.threadRequests.allSatisfy { $0.max == 50 })
        let history = try #require(session.threadHistory.history(for: thread))
        #expect(history.root?.body == "Root")
        #expect(history.replies.map(\.body) == (1...55).map { "Reply \($0)" })
        #expect(history.replies[5].presentationID == previous.presentationID)
    }

    @Test func aLoadInFlightKeepsCachedRepliesAndSerializesRequests() async {
        let (session, port) = online()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.loadThreadHistory(thread)

        let (release, gate) = makeGate()
        port.threadHistoryResponse = { _, _ in
            await gate()
            return page([reply(5), reply(6)], first: "archive-5")
        }
        let refresh = Task { await session.loadThreadHistory(thread) }
        await eventually { port.threadRequests.count == 2 }
        #expect(session.threadHistory.state(for: thread) == .loadingLatest)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5"])
        await session.loadOlderThreadHistory(thread)
        await session.loadThreadHistory(thread)
        #expect(port.threadRequests.count == 2)
        release()
        await refresh.value
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5", "Reply 6"])
    }

    @Test func closingAndReopeningKeepsTheFirstPageRequest() async {
        let (session, port) = online()
        var held: CheckedContinuation<Void, Never>?
        port.threadHistoryResponse = { _, _ in
            await withCheckedContinuation { held = $0 }
            try Task.checkCancellation()
            return page([root(), reply(1)], complete: true)
        }

        let firstOpen = Task { await session.openThread(thread) }
        await eventually { held != nil }
        firstOpen.cancel()
        session.closeThread(thread)
        await session.openThread(thread)
        held?.resume()
        await firstOpen.value

        #expect(port.threadRequests.count == 1)
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: false))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 1"])
    }

    @Test func reconnectRefreshDiscardsAnOlderPageFromBeforeTheGap() async {
        let (session, port) = online()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread)
        let (release, gate) = makeGate()
        port.threadHistoryResponse = { _, cursor in
            if cursor == nil { return page([reply(5), reply(6)], first: "archive-5") }
            await gate()
            return page([root(), reply(4)], complete: true)
        }
        let older = Task { await session.loadOlderThreadHistory(thread) }
        await eventually { port.threadRequests.count == 2 }

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        #expect(session.threadHistory.history(for: thread) == nil)
        session.status.connection = .online
        await session.reloadActiveConversation()

        release()
        await older.value
        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", nil])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5", "Reply 6"])
    }

    @Test func joinFailureAndOccupancyLossLeaveAnOpenThreadRetryableUntilRejoin() async {
        let (session, port) = online()
        let selfPresence = WirePresence(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: me.fullJID, statusCodes: [110])
        )
        let (release, gate) = makeGate()
        port.threadHistoryResponse = { _, _ in
            await gate()
            return page([reply(1)], complete: true)
        }
        let opening = Task { await session.openThread(thread) }
        await eventually { port.threadRequests.count == 1 }

        // The room may be absent from the directory, and a join error need
        // not include the MUC user payload that identifies self-presence.
        session.handle(.presence(WirePresence(from: selfPresence.from, kind: .error(condition: "forbidden"))))
        #expect(session.threadHistory.state(for: thread) == .unavailable)
        release()
        await opening.value
        #expect(session.threadHistory.history(for: thread) == nil)
        #expect(session.threadHistory.state(for: thread) == .unavailable)
        await session.retryThreadHistory(thread)
        #expect(port.joined == [room, room])
        #expect(port.threadRequests.count == 1)

        port.threadHistoryResponse = { _, _ in page([reply(2)], complete: true) }
        session.handle(.presence(selfPresence))
        await eventually { session.threadHistory.state(for: thread) == .ready(hasOlder: false) }
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 2"])

        session.handle(.presence(WirePresence(
            from: selfPresence.from, kind: .unavailable, occupant: selfPresence.occupant
        )))
        #expect(session.threadHistory.state(for: thread) == .unavailable)
        #expect(session.threadHistory.history(for: thread) == nil)
        port.threadHistoryResponse = { _, _ in page([reply(3)], complete: true) }
        session.handle(.presence(selfPresence))
        await eventually { session.threadHistory.state(for: thread) == .ready(hasOlder: false) }
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 3"])
        #expect(port.threadRequests.count == 3)
    }

    @Test func rejectedPresenceUpdateKeepsTheOccupantAndOpenThread() async {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port, handlesCalls: true)
        session.status.connection = .online
        let own = WirePresence(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: me.fullJID, statusCodes: [110])
        )
        let other = WirePresence(
            from: room.with(resource: "bob")!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: nil, statusCodes: []),
            groupCall: .init(isPreparing: false, media: .init(audio: true, video: false))
        )
        session.handle(.presence(own))
        session.handle(.presence(other))
        #expect(session.calls.groupPresence.participants[room]?.map(\.nick) == ["bob"])
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread)

        session.handle(.presence(WirePresence(from: own.from, kind: .error(condition: "forbidden"))))

        #expect(session.presence.joinedRooms.contains(room))
        #expect(session.presence.occupant(named: "bob", in: room) != nil)
        #expect(session.calls.groupPresence.participants[room]?.map(\.nick) == ["bob"])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5"])
    }

    @Test func closingOneOfTwoOpeningsKeepsTheQueuedReconnectRefresh() async {
        let (session, port) = online()
        let firstScreen = ConversationScreenID()
        let secondScreen = ConversationScreenID()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread, screen: firstScreen)
        await session.openThread(thread, screen: secondScreen)

        let (release, gate) = makeGate()
        port.threadHistoryResponse = { _, cursor in
            if cursor == nil { return page([reply(5), reply(6)], first: "archive-5") }
            await gate()
            return page([reply(4)], complete: true)
        }
        let older = Task { await session.loadOlderThreadHistory(thread) }
        await eventually { port.threadRequests.count == 3 }
        await session.reloadActiveConversation()
        session.closeThread(thread, screen: firstScreen)
        release()
        await older.value

        #expect(port.threadRequests.map(\.cursor) == [nil, nil, "archive-5", nil])
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 4", "Reply 5", "Reply 6"])
    }

    @Test func reopeningAnEvictedThreadFetchesTheNewestPageAndCanPageOlder() async {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(5)], first: "archive-5") : page([root(), reply(4)], complete: true)
        }
        await session.openThread(thread)
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 4", "Reply 5"])
        session.closeThread(thread)
        #expect(session.threadRoot(of: "reply-4", in: roomConversation)?.body == "Reply 4")

        let other = ThreadKey(room: room, threadID: "other")
        port.threadHistoryResponse = { _, _ in page([], complete: true) }
        await session.openThread(other)
        session.closeThread(other)
        #expect(session.threadHistory.history(for: thread) == nil)
        #expect(session.threadHistory.state(for: thread) == .idle)

        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(6)], first: "archive-6") : page([root(), reply(5)], complete: true)
        }
        await session.openThread(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 6"])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        await session.loadOlderThreadHistory(thread)
        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", nil, nil, "archive-6"])
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5", "Reply 6"])
    }

    @Test func closingOneScreenKeepsTheOtherScreensRepliesAndPagingCursor() async {
        let (session, port) = online()
        let firstScreen = ConversationScreenID()
        let secondScreen = ConversationScreenID()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread, screen: firstScreen)
        await session.openThread(thread, screen: secondScreen)
        session.closeThread(thread, screen: firstScreen)

        let other = ThreadKey(room: room, threadID: "other")
        port.threadPages[other.threadID] = page([], complete: true)
        await session.openThread(other)
        session.closeThread(other)

        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5"])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        port.threadHistoryResponse = { requested, cursor in
            requested == thread && cursor == "archive-5"
                ? page([root(), reply(4)], complete: true) : page([], complete: true)
        }
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 4", "Reply 5"])

        session.closeThread(thread, screen: secondScreen)
        await session.openThread(other)
        session.closeThread(other)
        #expect(session.threadHistory.history(for: thread) == nil)
        #expect(session.threadHistory.state(for: thread) == .idle)
    }

    @Test func anEvictedLoadCannotRepopulateTheClosedThreadCache() async {
        let (session, port) = online()
        let (release, gate) = makeGate()
        port.threadHistoryResponse = { requested, _ in
            if requested != thread { return page([], complete: true) }
            await gate()
            return page([reply(5)], first: "archive-5")
        }

        let opening = Task { await session.openThread(thread) }
        await eventually { port.threadRequests.count == 1 }
        session.closeThread(thread)
        let other = ThreadKey(room: room, threadID: "other")
        await session.openThread(other)
        session.closeThread(other)
        release()
        await opening.value

        #expect(session.threadHistory.history(for: thread) == nil)
        #expect(session.threadHistory.state(for: thread) == .idle)
    }

    @Test func aFailedFetchRetriesTheSameCursorAndRejectsAStalledPage() async {
        let (session, port) = online()
        port.failingThreads.insert(thread.threadID)
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .failedLatest)
        #expect(session.threadHistory.history(for: thread) == nil)

        port.failingThreads.removeAll()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.loadThreadHistory(thread)
        port.threadHistoryResponse = { _, _ in throw PortError.timeout }
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .failedOlder)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5"])

        port.threadHistoryResponse = { _, _ in page([reply(4)], first: "archive-5") }
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .failedOlder)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 5"])

        port.threadHistoryResponse = { _, _ in page([root(), reply(4)], complete: true) }
        await session.loadOlderThreadHistory(thread)
        #expect(port.threadRequests.map(\.cursor) == [nil, nil, "archive-5", "archive-5", "archive-5"])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: false))
    }

    @Test func anExpiredCursorRestartsFromLatestAndCanPageAgain() async {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(5)], first: "archive-5") : page([reply(4)], first: "archive-4")
        }
        await session.openThread(thread)
        await session.loadOlderThreadHistory(thread)

        port.threadHistoryResponse = { _, cursor in
            switch cursor {
            case "archive-4": throw ArchiveCursorError.expired
            case nil: throw PortError.timeout
            default:
                Issue.record("Unexpected cursor: \(cursor ?? "")")
                throw PortError.failed
            }
        }
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .failedLatest)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 4", "Reply 5"])
        var retraction = roomMessage(nil, from: "bob", stanzaID: "retraction")
        retraction.retractsID = "reply-5"
        session.route(retraction)
        #expect(session.threadHistory.history(for: thread)?.replies.last?.tombstone == .retracted)

        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(5), reply(6)], first: "archive-5") : page([root(), reply(3)], complete: true)
        }
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.id) == ["reply-5", "reply-6"])
        #expect(session.threadHistory.history(for: thread)?.replies.first?.tombstone == .retracted)
        await session.loadOlderThreadHistory(thread)
        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", "archive-4", nil, nil, "archive-5"])
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.id) == ["reply-3", "reply-5", "reply-6"])
    }

    @Test func recoveryDoesNotAdvertiseTheRejectedCursor() async {
        let (session, port) = online()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread)
        port.threadHistoryResponse = { _, cursor in
            if cursor != nil { throw ArchiveCursorError.expired }
            return page([reply(5)], first: "archive-5")
        }

        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .failedLatest)
        await session.loadOlderThreadHistory(thread)
        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", nil])
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .failedLatest)

        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(6)], first: "archive-6") : page([root(), reply(5)], complete: true)
        }
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        await session.loadOlderThreadHistory(thread)
        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", nil, nil, nil, "archive-6"])
    }

    @Test func closingTheThreadBeforeCursorFailureSkipsRecovery() async {
        let (session, port) = online()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread)
        let (release, gate) = makeGate()
        port.threadHistoryResponse = { _, cursor in
            if cursor == nil { return page([reply(6)], first: "archive-6") }
            await gate()
            throw ArchiveCursorError.expired
        }

        let older = Task { await session.loadOlderThreadHistory(thread) }
        await eventually { port.threadRequests.count == 2 }
        session.closeThread(thread)
        release()
        await older.value

        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5"])
    }

    @Test func aLatePageFromThePreviousStreamCannotReplaceReconnectedHistory() async {
        let (session, port) = online()
        port.threadPages[thread.threadID] = page([reply(5)], first: "archive-5")
        await session.openThread(thread)
        let (release, gate) = makeGate()
        port.threadHistoryResponse = { _, cursor in
            if cursor == nil { return page([reply(60)], first: "archive-60") }
            await gate()
            return page([root(), reply(4)], complete: true)
        }

        let older = Task { await session.loadOlderThreadHistory(thread) }
        await eventually { port.threadRequests.count == 2 }
        await session.reloadActiveConversation()
        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        await session.reloadActiveConversation()
        release()
        await older.value

        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", nil])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == ["Reply 60"])
    }

    @Test func overlappingRefreshKeepsTheLoadedOlderWindow() async throws {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(5)], first: "archive-5") : page([reply(4)], first: "archive-4")
        }
        await session.loadThreadHistory(thread)
        await session.loadOlderThreadHistory(thread)
        let previous = try #require(session.threadHistory.history(for: thread)?.replies.first)
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? page([reply(5), reply(6)], first: "archive-5") : page([root()], complete: true)
        }
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.first?.presentationID == previous.presentationID)
        await session.loadOlderThreadHistory(thread)
        #expect(port.threadRequests.map(\.cursor) == [nil, "archive-5", nil, "archive-4"])
    }

    @Test func anOlderReplyReceivesItsNewerCorrectionAndLiveCopiesAreDeduplicated() async throws {
        let (session, port) = online()
        var correction = reply(6)
        correction.body = "Corrected"
        correction.replacesID = "client-4"
        port.threadHistoryResponse = { _, cursor in
            cursor == nil
                ? page([reply(5), correction], first: "archive-5")
                : page([root(), reply(4), reply(5)], complete: true)
        }
        var live = reply(5)
        live.source = .live
        live.body = "Live reply"
        session.route(live)

        await session.loadThreadHistory(thread)
        await session.loadOlderThreadHistory(thread)

        let history = try #require(session.threadHistory.history(for: thread))
        let liveReplies = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(ThreadHistory.merged(live: liveReplies, fetched: history.replies).map(\.body) == ["Corrected", "Live reply"])
    }

    private func makeGate() -> (() -> Void, () async -> Void) {
        let (stream, continuation) = AsyncStream<Void>.makeStream()
        return ({ continuation.finish() }, { for await _ in stream {} })
    }

    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        return (session, port)
    }

    private func root() -> WireMessage {
        roomMessage("Root", from: "bob", stanzaID: thread.threadID, at: date(0), source: .archive(mamID: "archive-root"))
    }

    private func reply(_ number: Int) -> WireMessage {
        var message = roomMessage(
            "Reply \(number)", from: "bob", stanzaID: "reply-\(number)", originID: "client-\(number)",
            at: date(TimeInterval(number)), source: .archive(mamID: "archive-\(number)")
        )
        message.thread = thread.threadID
        return message
    }

    private func page(_ messages: [WireMessage], first: String? = nil, complete: Bool = false) -> ArchivePage {
        ArchivePage(messages: messages, first: first, isComplete: complete)
    }
}
