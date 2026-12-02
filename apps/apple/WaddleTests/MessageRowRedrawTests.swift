#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

/// Which message rows do work when something changes. Every loaded message
/// has a row, so a change has to cost the rows it does not show in next to
/// nothing: none are drawn again, and they read the stores again only when
/// one of the stores they read changed (#3084).
@MainActor
final class MessageRowRedrawTests: XCTestCase {
    /// How many rows read the stores again, and how many of them were drawn again.
    struct Work: Equatable {
        var resolved = 0
        var drawn = 0
    }

    /// What the rows did since last asked, from their signposts.
    final class Recorder: @unchecked Sendable {
        var work = Work()

        func take() -> Work {
            defer { work = Work() }
            return work
        }
    }

    /// The feed of a conversation, rebuilt when its timeline changes.
    private struct Feed: View {
        @Environment(SessionCoordinator.self) private var session
        let conversation: ConversationID

        var body: some View {
            let feed = TimelineFeed(
                items: session.timelines.timeline(for: conversation).feedItems,
                layout: .init(unreadAnchorID: nil, groupingWindow: Theme.groupingWindow, newestFirst: false, calendar: .current)
            )
            VStack(alignment: .leading, spacing: 0) {
                ForEach(feed.entries) { entry in
                    MessageRow(entry: entry) { _ in /* drawn only */ }
                }
            }
        }
    }

    func testAChangeCostsOnlyTheRowsItShowsIn() async throws {
        let recorder = Recorder()
        let sample = SampleSession(performanceSignposts: PerformanceSignposts { event in
            switch event {
            case .point(.resolveMessageRow): recorder.work.resolved += 1
            case .point(.drawMessageRow): recorder.work.drawn += 1
            default: break
            }
        })
        let general = SampleSession.general
        sample.seedGeneral()
        sample.join(general, as: .member, role: .participant)
        let conversation = ConversationID.room(general)
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: nil)
        let window = host(sample.host(Feed(conversation: conversation)).environment(actions))
        defer { window.close() }
        try await settle()
        // mika's two, jo's, priya's and our own.
        let rows = sample.coordinator.timelines.timeline(for: conversation).feedItems.map(\.presentationID)
        XCTAssertEqual(rows.count, 5)
        XCTAssertEqual(recorder.take(), Work(resolved: 5, drawn: 5), "every row is drawn once to begin with")
        actions.keyboard.update(rows: rows, newestFirst: false)

        // Someone who wrote none of the rows changes in the room, then the
        // keyboard focus goes to the newest row and leaves it again.
        var isAway = false
        func round() async throws -> Work {
            isAway.toggle()
            sample.occupy(general, nick: "theo", jid: SampleSession.theo, affiliation: .member, show: isAway ? "away" : nil)
            try await settle()
            actions.keyboard.move(.up)
            try await settle()
            actions.keyboard.clear()
            try await settle()
            return recorder.take()
        }
        // Every row reads the room's occupants again and none is drawn; then
        // the one row that gains and loses the focus is read and drawn twice.
        let quiet = Work(resolved: rows.count + 2, drawn: 2)
        // SwiftUI works out how to compare a kind of view in the background,
        // and until it has, every update of one counts as a change (#2701).
        // It is done once, so the rounds go on until one is quiet, and from
        // there it must hold.
        for _ in 0..<Self.mostWarmUpRounds {
            if try await round() == quiet { break }
        }
        for _ in 0..<3 {
            let done = try await round()
            XCTAssertEqual(done, quiet)
        }

        sample.occupy(SampleSession.design, nick: "mika", jid: SampleSession.mika, affiliation: .owner)
        try await settle()
        XCTAssertEqual(recorder.take(), Work(), "presence in another room reaches no row")

        sample.occupy(general, nick: "mika", jid: SampleSession.mika, affiliation: .owner)
        try await settle()
        XCTAssertEqual(recorder.take(), Work(resolved: rows.count, drawn: 2), "an author's new standing draws that author's rows")

        sample.coordinator.timelines.ingest(WireMessage(
            source: .live, type: .groupchat, from: general.with(resource: "theo"),
            to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(messageID: "m6", originID: "m6", stanzaID: nil, stanzaIDs: []),
            timestamp: date(60), body: "Tagged."
        ))
        try await settle()
        XCTAssertEqual(recorder.take(), Work(resolved: 1, drawn: 1), "a new message draws its own row")
    }

    /// Far more than a busy machine has needed.
    private static let mostWarmUpRounds = 50

    private func settle() async throws {
        try await Task.sleep(for: .milliseconds(200))
    }

    private func host(_ view: some View) -> NSWindow {
        let window = NSWindow(
            contentRect: CGRect(x: -20_000, y: -20_000, width: 600, height: 900), styleMask: [.titled],
            backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: view.frame(width: 600, height: 900, alignment: .top))
        window.orderFront(nil)
        return window
    }
}
#endif
