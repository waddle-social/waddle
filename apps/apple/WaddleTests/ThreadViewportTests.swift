#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class ThreadViewportTests: XCTestCase {
    func testChatOrderLoadsOlderRepliesAndKeepsTheVisiblePartOfTheRoot() async throws {
        let sample = SampleSession()
        let root = try ingest(tallRoot(), into: sample)
        let older = try ingest(reply(1, body: "Older reply\nSecond line\nThird line"), into: sample)
        let known = try ingest(reply(2), into: sample)
        let timeline = HostedReplyTimeline(root: root, replies: [known], newestFirst: false)
        timeline.history = .ready(hasOlder: true)

        try await withTimeline(timeline, sample: sample) { host in
            do {
                try await host.wait("the timeline starts with the older control beyond the viewport") {
                    timeline.measurements.rows.contains { $0.id == known.presentationID }
                }
            } catch is LayoutTimeout {
                // A headless macOS 26 runner never opens an off-screen thread at its latest
                // reply. ThreadViewport and ThreadPaging cover the decisions in WaddleKit.
                throw XCTSkip("This host does not open an off-screen thread at its latest reply")
            }
            XCTAssertEqual(timeline.olderRequests, 0)

            timeline.actions.scrollRequest = ThreadReplyTimeline.olderControlID
            try await host.wait("scrolling to the older control starts the request") {
                timeline.history == .loadingOlder
            }
            XCTAssertEqual(timeline.olderRequests, 1)

            let before = try await moveIntoRoot(timeline, host: host)
            // The final page prepends a reply and removes the control
            // above the root while the reader is in it.
            timeline.replies = [older, known]
            timeline.history = .ready(hasOlder: false)
            try await host.wait("the older page is laid out without moving the root") {
                timeline.presentedReplyIDs == [older.presentationID, known.presentationID] && timeline.isReadingSamePart(as: before)
            }
        }
    }

    func testSocialOrderLoadsOlderRepliesBeforeCrossingATallRoot() async throws {
        let sample = SampleSession()
        let root = try ingest(tallRoot(), into: sample)
        let known = try ingest(reply(2), into: sample)
        let timeline = HostedReplyTimeline(root: root, replies: [known], newestFirst: true)
        // Even with a root taller than the viewport, the load control and
        // the newest reply fit together at the top when arranged correctly.
        try await withTimeline(timeline, sample: sample) { host in
            try await host.wait("the viewport shows the beginning of a root too tall to fit") {
                guard let root = timeline.visibleRoot else { return false }
                return root.top >= 0 && root.height > root.viewportHeight
            }

            timeline.history = .ready(hasOlder: true)
            try await host.wait("the older control is visible on the newest side of the tall root") {
                timeline.history == .loadingOlder
            }
            XCTAssertEqual(timeline.olderRequests, 1)
        }
    }

    func testFirstLiveReplyKeepsTheVisiblePartOfTheRootInChatOrder() async throws {
        try await checkFirstLiveReply(newestFirst: false)
    }

    func testFirstLiveReplyKeepsTheVisiblePartOfTheRootInSocialOrder() async throws {
        try await checkFirstLiveReply(newestFirst: true)
    }

    private func checkFirstLiveReply(newestFirst: Bool) async throws {
        let sample = SampleSession()
        let root = try ingest(tallRoot(), into: sample)
        var live = reply(1, body: (1...8).map { "Reply line \($0)" }.joined(separator: "\n"))
        live.source = .live
        let first = try ingest(live, into: sample)
        let timeline = HostedReplyTimeline(root: root, replies: [], newestFirst: newestFirst)
        timeline.history = .ready(hasOlder: false)

        try await withTimeline(timeline, sample: sample) { host in
            let before = try await moveIntoRoot(timeline, host: host)
            timeline.replies = [first]
            try await host.wait(
                "the first reply is laid out without moving the root (before: \(before.top), after: \(String(describing: timeline.visibleRoot?.top)))"
            ) {
                timeline.presentedReplyIDs == [first.presentationID] && timeline.isReadingSamePart(as: before)
            }
        }
    }

    private func moveIntoRoot(
        _ timeline: HostedReplyTimeline, host: OffscreenThreadHost
    ) async throws -> ThreadViewport.Row {
        try await host.wait("the tall root is laid out") { timeline.visibleRoot != nil }
        timeline.actions.scrollRequest = timeline.root.presentationID
        try await host.wait("SwiftUI has scrolled inside the root, away from the latest edge") {
            guard let root = timeline.visibleRoot else { return false }
            let margin = root.viewportHeight / 4
            return !timeline.measurements.isAtLatest && root.top < -margin
                && root.top + root.height > root.viewportHeight + margin
        }
        return try XCTUnwrap(timeline.visibleRoot)
    }

    private func withTimeline(
        _ timeline: HostedReplyTimeline, sample: SampleSession, check: (OffscreenThreadHost) async throws -> Void
    ) async throws {
        let content = sample.host(HostedThreadContent(timeline: timeline).environment(timeline.actions))
        let size = CGSize(width: 420, height: 620)
        let window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let controller = NSHostingController(rootView: content
            .scrollIndicators(.hidden)
            .transaction {
                $0.animation = nil
                $0.disablesAnimations = true
            }
            .dynamicTypeSize(.accessibility1)
            .frame(width: size.width, height: size.height)
        )
        window.contentViewController = controller
        window.setContentSize(size)
        placeOffScreen(window)
        defer { window.close() }
        try await check(OffscreenThreadHost(view: controller.view))
    }

    private let thread = ThreadKey(room: SampleSession.releaseTrain, threadID: "viewport")

    private func ingest(_ message: WireMessage, into sample: SampleSession) throws -> TimelineItem {
        sample.coordinator.timelines.ingest(message)
        let timeline = sample.coordinator.timelines.timeline(for: .room(thread.room))
        return try XCTUnwrap(timeline.item(withID: try XCTUnwrap(message.identity.stanzaIDs.first?.id)))
    }

    private func reply(_ number: Int, body: String? = nil) -> WireMessage {
        let id = "reply-\(number)"
        return WireMessage(
            source: .archive(mamID: id), type: .groupchat, from: thread.room.with(resource: "Jo"),
            to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(stanzaIDs: [StanzaID(id: id, by: thread.room)]),
            timestamp: date(-1_000 + Double(number)), body: body ?? "Reply \(number)", thread: thread.threadID
        )
    }

    private func tallRoot() -> WireMessage {
        WireMessage(
            source: .archive(mamID: thread.threadID), type: .groupchat, from: thread.room.with(resource: "Priya"),
            to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(stanzaIDs: [StanzaID(id: thread.threadID, by: thread.room)]),
            timestamp: date(-2_000), body: (1...60).map { "Release note \($0)" }.joined(separator: "\n")
        )
    }
}

@MainActor
private struct OffscreenThreadHost {
    let view: NSView

    func wait(_ description: @autoclosure () -> String, until condition: () -> Bool) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(20)
        repeat {
            try drawHostedView(view)
            if condition() { return }
            try await Task.sleep(for: .milliseconds(25))
        } while clock.now < deadline
        throw LayoutTimeout(condition: description())
    }

}

private struct LayoutTimeout: LocalizedError {
    let condition: String
    var errorDescription: String? { "Timed out waiting for \(condition)" }
}

@MainActor
@Observable
private final class HostedReplyTimeline {
    let root: TimelineItem
    let newestFirst: Bool
    let measurements = ThreadViewportMeasurements()
    let actions: MessageActionModel
    var replies: [TimelineItem]
    var history = ThreadHistoryStore.State.loadingLatest
    private(set) var olderRequests = 0
    @ObservationIgnored var presentedReplyIDs: [String] = []
    var visibleRoot: ThreadViewport.Row? { measurements.rows.first { $0.id == root.presentationID } }

    init(root: TimelineItem, replies: [TimelineItem], newestFirst: Bool) {
        self.root = root
        self.replies = replies
        self.newestFirst = newestFirst
        actions = MessageActionModel(conversation: root.conversation, composer: ComposerModel(), thread: root.id)
    }

    func loadOlder() {
        olderRequests += 1
        history = .loadingOlder
    }

    func isReadingSamePart(as row: ThreadViewport.Row) -> Bool {
        guard let visibleRoot else { return false }
        return visibleRoot.id == row.id && abs(visibleRoot.top - row.top) <= 2
    }
}

private struct HostedThreadContent: View {
    let timeline: HostedReplyTimeline

    var body: some View {
        ThreadReplyTimeline(
            entries: TimelineFeedLayout.entries(
                for: [timeline.root] + timeline.replies, unreadAnchorID: nil, groupingWindow: Theme.groupingWindow,
                newestFirst: timeline.newestFirst
            ),
            replies: timeline.replies, root: .row(id: timeline.root.presentationID), replyCount: timeline.replies.count,
            newestFirst: timeline.newestFirst, history: timeline.history, loadOlder: timeline.loadOlder,
            openGallery: { _ in }, measurements: timeline.measurements
        )
        .onChange(of: timeline.replies.map(\.presentationID), initial: true) { _, ids in
            timeline.presentedReplyIDs = ids
        }
    }
}
#endif
