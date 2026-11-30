import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

/// Night and Daylight goldens for the thread screen: a thread whose reply
/// has a sub-thread, that sub-thread open with its breadcrumb, and a
/// reply's hover toolbar. Shown
/// as the inspector shows it on a Mac and as pushed on a phone. Compared on
/// the OS the goldens were recorded on; see `assertScreenSnapshot`.
@MainActor
final class ThreadScreenSnapshotTests: XCTestCase {
    func testAReplyWithASubThread() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        try await assertScreenSnapshot(of: sample.host(Self.thread("root")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
    }

    func testAnOpenSubThreadWithTheWayBack() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        try await assertScreenSnapshot(of: sample.host(Self.thread("reply-2")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
    }

    /// The pointer over Jo's reply: its toolbar, with "Reply in thread"
    /// starting a sub-thread on it.
    func testAReplysHoverToolbar() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let row = try XCTUnwrap(sample.coordinator.timelines.timeline(for: .room(SampleSession.releaseTrain)).item(withID: "reply-1"))
        try await assertScreenSnapshot(of: sample.host(Self.thread("root", toolbarRow: row.presentationID)), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
    }

    #if os(macOS)
    func testFirstPageLoadingWithAKnownRoot() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread(replies: 0)
        let (waiting, release) = AsyncStream<Void>.makeStream()
        sample.port.threadHistoryResponse = { _, _ in
            for await _ in waiting {}
            return ArchivePage(messages: [], first: nil, isComplete: true)
        }
        defer { release.finish() }

        try await assertScreenSnapshot(of: sample.host(Self.thread("root")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
        XCTAssertFalse(sample.port.threadRequests.isEmpty)
    }

    func testSettledThreadWithOnlyItsRoot() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread(replies: 0)
        try await assertScreenSnapshot(of: sample.host(Self.thread("root")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
    }

    func testFirstPageFailureOffersRetry() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread(replies: 0)
        sample.port.failingThreads.insert("root")
        try await assertScreenSnapshot(of: sample.host(Self.thread("root")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
    }

    func testOneReplyCentredDividerInSocialOrderAtLargeType() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread(replies: 1)
        let previous = sample.app.preferences.messageOrder
        sample.app.preferences.messageOrder = .social
        defer { sample.app.preferences.messageOrder = previous }
        try await assertScreenSnapshot(
            of: sample.host(Self.thread("root").dynamicTypeSize(.accessibility1)), size: Self.size,
            clearsKeyboardFocus: Self.clearsKeyboardFocus
        )
    }

    func testManyRepliesCentredDivider() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        try await assertScreenSnapshot(of: sample.host(Self.thread("root")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
    }

    func testLiveCallHeaderWithFetchedRoot() async throws {
        let sample = SampleSession()
        sample.seedCallThread()
        try await assertFetchedCallThreadSnapshot(sample)
        XCTAssertEqual(sampleCallStatus(sample)?.action, .join)
    }

    func testLiveCallHeaderWhileInAnotherCall() async throws {
        let sample = SampleSession()
        sample.seedCallThread()
        let started = await sample.coordinator.calls.startCall(
            to: SampleSession.mika, media: CallMedia(audio: true, video: false)
        )
        XCTAssertTrue(started)
        defer { sample.coordinator.calls.clear() }

        try await assertFetchedCallThreadSnapshot(sample)
        let card = try XCTUnwrap(sampleCallStatus(sample))
        XCTAssertEqual(card.action, .busy)
        XCTAssertTrue(card.spoken.contains("In another call"))
    }

    func testEndedCallHeaderWithDuration() async throws {
        let sample = SampleSession()
        sample.seedCallThread()
        let room = SampleSession.releaseTrain
        for message in try XCTUnwrap(sample.port.threadPages["call-chat"]).messages {
            sample.coordinator.timelines.ingest(message)
        }
        var fastening = WireMessage(
            type: .groupchat, from: JID(parsing: room.description), to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(messageID: "call-ended")
        )
        fastening.callThreadEnded = CallThreadEnded(anchorID: "call-origin", duration: 300)
        sample.coordinator.timelines.ingest(fastening)
        try await assertScreenSnapshot(of: sample.host(Self.thread("call-chat")), size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus)
        XCTAssertEqual(sampleCallStatus(sample)?.title, "Call ended · 5m")
    }

    private func assertFetchedCallThreadSnapshot(
        _ sample: SampleSession, testName: String = #function, line: UInt = #line
    ) async throws {
        let thread = ThreadKey(room: SampleSession.releaseTrain, threadID: "call-chat")
        XCTAssertNil(sample.coordinator.threadRoot(of: thread.threadID, in: .room(thread.room)), line: line)
        // Both themes start with the same archive-backed root and reply.
        await sample.coordinator.loadThreadHistory(thread)
        _ = try XCTUnwrap(sample.coordinator.threadHistory.history(for: thread)?.root, line: line)

        try await assertScreenSnapshot(
            // The single reply fits without scrolling. Keep the width
            // independent of the host's preferred macOS scroller style.
            of: sample.host(Self.thread(thread.threadID).scrollIndicators(.hidden, axes: .vertical)),
            size: Self.size, clearsKeyboardFocus: Self.clearsKeyboardFocus, testName: testName, line: line
        )
    }

    private func sampleCallStatus(_ sample: SampleSession) -> CallAnchorCard? {
        sample.coordinator.threadRoot(of: "call-chat", in: .room(SampleSession.releaseTrain))
            .flatMap { sample.coordinator.callAnchorCard(for: $0) }
    }
    #endif

    #if os(macOS)
    private static let clearsKeyboardFocus = true
    #else
    private static let clearsKeyboardFocus = false
    #endif

    private static func thread(_ rootID: String, toolbarRow: String? = nil) -> some View {
        NavigationStack {
            // The seeded messages are 11 to 15 minutes old at this time.
            ThreadScreen(conversation: .room(SampleSession.releaseTrain), rootID: rootID, clock: date(0), toolbarRow: toolbarRow)
        }
        #if os(macOS)
        // Where a Mac shows a thread.
        .environment(\.isInInspector, true)
        #endif
    }

    #if os(macOS)
    /// About the inspector's width beside a conversation.
    private static let size = CGSize(width: 420, height: 620)
    #else
    private static let size = CGSize.phone
    #endif
}

extension SampleSession {
    /// A thread in release-train: Priya's root, two replies, and a
    /// sub-thread of two messages under Mika's reply.
    func seedThreadWithSubThread(replies: Int = 2) {
        let room = Self.releaseTrain
        func message(_ id: String, _ nick: String, _ body: String, age: TimeInterval, thread: String?, parent: String? = nil) -> WireMessage {
            WireMessage(
                source: .archive(mamID: id),
                type: .groupchat,
                from: room.with(resource: nick)!,
                to: Self.ana.jid.with(resource: "phone")!,
                identity: MessageIdentity(
                    messageID: nil,
                    originID: nil,
                    stanzaID: StanzaID(id: id, by: room),
                    stanzaIDs: [StanzaID(id: id, by: room)]
                ),
                timestamp: date(-age),
                body: body,
                thread: thread,
                parentThread: parent
            )
        }
        let messages = [
            message("root", "Priya", "Shall we move the release to Thursday?", age: 900, thread: nil),
            message("reply-1", "Jo", "Thursday works for me.", age: 840, thread: "root"),
            message("reply-2", "Mika", "Android needs one more day for room history.", age: 780, thread: "root"),
            message("sub-1", "Theo", "I can pair on it tomorrow morning.", age: 720, thread: "reply-2", parent: "root"),
            message("sub-2", "Mika", "Perfect, I'll send an invite.", age: 660, thread: "reply-2", parent: "root"),
        ]
        for message in replies < 2 ? Array(messages.prefix(replies + 1)) : messages {
            coordinator.timelines.ingest(message)
        }
    }

    func seedCallThread() {
        let room = Self.releaseTrain
        var announcement = WireMessage(
            source: .archive(mamID: "call-stanza"), type: .groupchat, from: JID(parsing: room.description),
            to: Self.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(originID: "call-origin", stanzaIDs: [StanzaID(id: "call-stanza", by: room)]),
            timestamp: date(-900), body: "Priya started a call", thread: "call-chat"
        )
        announcement.callThread = CallThreadAnchor(kind: .room, hasVideo: true, initiator: Self.priya, started: date(-900))
        let reply = WireMessage(
            source: .archive(mamID: "call-reply"), type: .groupchat, from: room.with(resource: "Jo"),
            to: Self.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(stanzaIDs: [StanzaID(id: "call-reply", by: room)]),
            timestamp: date(-840), body: "Joining in a minute.", thread: "call-chat"
        )
        port.threadPages["call-chat"] = ArchivePage(messages: [announcement, reply], first: "call-stanza", isComplete: true)
        _ = coordinator.presence.apply(WirePresence(
            from: room.with(resource: Self.ana.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: Self.ana.fullJID, statusCodes: [110])
        ))
        coordinator.updateRoomCallPresence(WirePresence(
            from: room.with(resource: "Priya")!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: Self.priya.with(resource: "phone"), statusCodes: []),
            groupCall: .init(isPreparing: false, media: .init(audio: true, video: true))
        ))
        var live = announcement
        live.source = .live
        live.timestamp = nil
        coordinator.route(live)
        // The client saw the call start, but the thread must load its root.
        coordinator.timelines.clear()
    }
}
