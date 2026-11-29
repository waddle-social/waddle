import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

#if os(macOS)
@MainActor
final class InboxSnapshotTests: XCTestCase {
    func testLoadingUnread() async throws {
        let sample = emptyInbox()
        sample.port.inboxFetches.isHolding = true
        let refresh = Task { await sample.coordinator.reloadUnreadOverview() }
        defer {
            sample.port.inboxFetches.isHolding = false
            sample.port.inboxFetches.release()
        }

        try await assertInbox(sample, precision: 0.998)

        XCTAssertEqual(sample.port.inboxFetches.count, 1)
        XCTAssertTrue(sample.coordinator.unreadOverview.isLoading)
        XCTAssertTrue(sample.coordinator.unreadOverview.groups.isEmpty)
        sample.port.inboxFetches.release()
        await refresh.value
    }

    func testFailedRefreshWithCachedRows() async throws {
        let sample = emptyInbox()
        let message = archived("The release notes are ready for review.", id: "notes", age: 600)
        sample.port.inbox = [entry(unread: 1, latest: "notes")]
        sample.port.historyPages = [page([message])]
        await sample.coordinator.reloadUnreadOverview()
        sample.port.failsInboxFetch = true
        await sample.coordinator.reloadUnreadOverview()

        XCTAssertTrue(sample.coordinator.unreadOverview.didFail)
        XCTAssertEqual(sample.coordinator.unreadOverview.groups.first?.messages.map(\.id), ["notes"])
        try await assertInbox(sample)
    }

    func testFailedRefreshWithNoRows() async throws {
        let sample = emptyInbox()
        sample.port.failsInboxFetch = true
        await sample.coordinator.reloadUnreadOverview()

        XCTAssertTrue(sample.coordinator.unreadOverview.didFail)
        XCTAssertTrue(sample.coordinator.unreadOverview.groups.isEmpty)
        try await assertInbox(sample)
    }

    func testUnavailableThreadPreview() async throws {
        let sample = emptyInbox()
        let message = archived("We can tag the release after the huddle.", id: "tag", age: 600)
        sample.port.inbox = [entry(unread: 1, latest: "tag"), threadEntry(latest: "reply")]
        sample.port.historyPages = [page([message])]
        sample.port.failingThreads = ["release"]
        await sample.coordinator.reloadUnreadOverview()

        let group = try XCTUnwrap(sample.coordinator.unreadOverview.groups.first)
        XCTAssertEqual(group.messages.map(\.id), ["tag"])
        XCTAssertEqual(group.threads.first?.preview, .unavailable)
        try await assertInbox(sample)
    }

    func testRichMessages() async throws {
        let sample = emptyInbox()
        var long = archived("""
            Release update
            The server tests are green.
            Jo has checked history on Android.
            Mika is reviewing the release notes.
            Priya will tag the build after the huddle.
            The last step is to announce the release.
            """, id: "update", age: 720)
        long.markupSpans = [MarkupSpan(kind: .bold, start: 0, end: 14)]
        let url = URL(string: "https://waddle.test/releases")!
        var link = archived(url.absoluteString, id: "link", age: 660)
        link.linkPreviews = [LinkPreview(
            url: url, title: "Release notes", summary: "Changes in the new build", imageURL: nil,
            imageAlt: nil, originalURL: url.absoluteString
        )]
        var attachment = archived("Here is the release checklist.", id: "file", age: 600)
        attachment.sharedFiles = [SharedFile(
            url: URL(string: "https://files.waddle.test/checklist.txt")!, name: "checklist.txt", mediaType: "text/plain", size: 1024
        )]
        var withheld = archived("A photo from the meetup.", id: "photo", age: 540)
        withheld.from = SampleSession.general.with(resource: "Kai")
        withheld.authorRealJID = bare("kai@away.example")
        withheld.sharedFiles = [SharedFile(
            url: URL(string: "https://files.away.example/meetup.jpg")!, name: "meetup.jpg", mediaType: "image/jpeg", disposition: .inline
        )]
        var retracted = archived(nil, id: "retracted", age: 480)
        retracted.thread = "release"
        retracted.isRetracted = true

        sample.port.inbox = [entry(unread: 4, latest: "photo"), threadEntry(latest: "retracted")]
        sample.port.historyPages = [page([long, link, attachment, withheld])]
        sample.port.threadPages["release"] = page([retracted])
        await sample.coordinator.reloadUnreadOverview()

        let group = try XCTUnwrap(sample.coordinator.unreadOverview.groups.first)
        XCTAssertEqual(group.messages.map(\.id), ["update", "link", "file", "photo"])
        XCTAssertEqual(group.threads.first?.messages.first?.tombstone, .retracted)
        try await assertInbox(sample, height: 880)
    }

    private func emptyInbox() -> SampleSession {
        let sample = SampleSession()
        sample.coordinator.unread.set(0, for: .room(SampleSession.releaseTrain))
        sample.coordinator.unread.set(0, for: .room(SampleSession.design))
        return sample
    }

    private func assertInbox(
        _ sample: SampleSession, height: CGFloat = 430, precision: Float = 0.9995,
        testName: String = #function, line: UInt = #line
    ) async throws {
        try await assertScreenSnapshot(
            of: sample.host(NavigationStack { InboxScreen(style: .sidebar) }),
            size: CGSize(width: 640, height: height), precision: precision, testName: testName, line: line
        )
    }

    private func entry(unread: Int, latest: String) -> InboxEntry {
        InboxEntry(partner: SampleSession.general, kind: .room, lastStanzaID: latest, lastUpdated: 20, unread: unread, preview: nil)
    }

    private func threadEntry(latest: String) -> InboxEntry {
        InboxEntry(
            partner: SampleSession.general, kind: .room, lastStanzaID: latest, lastUpdated: 21, unread: 1, preview: nil,
            thread: .init(id: "release", title: "Release plan")
        )
    }

    private func archived(_ body: String?, id: String, age: TimeInterval) -> WireMessage {
        let room = SampleSession.general
        let stanza = StanzaID(id: id, by: room)
        return WireMessage(
            source: .archive(mamID: id), type: .groupchat, from: room.with(resource: "Priya"),
            to: SampleSession.ana.jid.with(resource: "mac"),
            identity: MessageIdentity(messageID: nil, originID: nil, stanzaID: stanza, stanzaIDs: [stanza]),
            timestamp: date(-age), body: body
        )
    }

    private func page(_ messages: [WireMessage]) -> ArchivePage {
        ArchivePage(messages: messages, first: messages.first?.identity.stanzaID?.id, isComplete: true)
    }
}
#endif
