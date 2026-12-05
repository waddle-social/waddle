#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class ThreadViewportTests: XCTestCase {
    func testMeasuredThreadRowsReceiveTheGalleryAction() async throws {
        let sample = SampleSession()
        var shortRoot = tallRoot()
        shortRoot.body = "Release note"
        let root = try ingest(shortRoot, into: sample)
        let known = try ingest(reply(2), into: sample)
        let timeline = HostedReplyTimeline(root: root, replies: [known], newestFirst: false)
        var inspected: Set<String> = []
        var openings: [String: TimelineOpenImage] = [:]
        timeline.measurements.rowProbe = { id in
            AnyView(ThreadImageOpeningProbe { opening in
                inspected.insert(id)
                openings[id] = opening
            })
        }
        defer { timeline.measurements.rowProbe = nil }

        try await withTimeline(timeline, sample: sample) { host in
            let rowIDs = [root.presentationID, known.presentationID]
            try await host.wait("both measured rows read their environment") {
                Set(rowIDs).isSubset(of: inspected)
            }
            let url = try XCTUnwrap(URL(string: "https://example.com/photo.jpg"))
            for id in rowIDs {
                let opening = try XCTUnwrap(openings[id], "The gallery action is available to the measured row")
                let selection = MediaGallery.Image.ID(row: id, source: .inline(url))
                opening.open(selection)
                XCTAssertEqual(timeline.gallerySelection, selection)
            }
        }
    }

    func testChatOrderRequestsOlderRepliesWhenTheControlFits() async throws {
        let sample = SampleSession()
        var shortRoot = tallRoot()
        shortRoot.body = "Release note"
        let root = try ingest(shortRoot, into: sample)
        let known = try ingest(reply(2), into: sample)
        let timeline = HostedReplyTimeline(root: root, replies: [known], newestFirst: false)

        try await withTimeline(timeline, sample: sample) { host in
            try await host.wait("the root and reply fit in the viewport") {
                timeline.visibleRoot != nil && timeline.measurements.rows.contains { $0.id == known.presentationID }
            }
            timeline.history = .ready(hasOlder: true)
            try await host.wait("the visible older control starts the request") {
                timeline.history == .loadingOlder
            }
            XCTAssertEqual(timeline.olderRequests, 1)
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
    var gallerySelection: MediaGallery.Image.ID?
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
}

private struct HostedThreadContent: View {
    let timeline: HostedReplyTimeline

    var body: some View {
        ThreadReplyTimeline(
            feed: TimelineFeed(
                items: [timeline.root] + timeline.replies,
                layout: .init(
                    unreadAnchorID: nil, groupingWindow: Theme.groupingWindow,
                    newestFirst: timeline.newestFirst, calendar: .current
                )
            ),
            replies: timeline.replies, root: .row(id: timeline.root.presentationID), replyCount: timeline.replies.count,
            history: timeline.history, loadOlder: timeline.loadOlder,
            openGallery: { timeline.gallerySelection = $0 }, measurements: timeline.measurements
        )
    }
}

private struct ThreadImageOpeningProbe: View {
    @Environment(\.timelineOpenImage) private var opening
    let report: (TimelineOpenImage?) -> Void

    var body: some View {
        Color.clear
            .allowsHitTesting(false)
            .accessibilityHidden(true)
            .onAppear { report(opening) }
    }
}
#endif
