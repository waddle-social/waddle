import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

#if os(macOS)
import AppKit

@MainActor
final class InboxSnapshotTests: XCTestCase {
    func testInboxRefreshKeyChangesWhenHeldDiscoveryFindsTheRoom() async throws {
        let sample = emptyInbox()
        let session = sample.coordinator
        session.directory.apply(.empty)
        sample.port.topology = Topology(spaces: [], channels: [Channel(roomJID: SampleSession.general, name: "general")])
        sample.port.holdsTopology = true
        let discovery = Task { await session.refreshDirectory() }
        defer { sample.port.releaseTopology() }
        for _ in 0..<100 where sample.port.heldTopology.isEmpty { await Task.yield() }
        XCTAssertEqual(sample.port.heldTopology.count, 1)

        sample.port.inbox = [entry(unread: 1, latest: "new")]
        await session.loadUnreadOverviewIfNeeded()
        XCTAssertTrue(session.unreadOverview.groups.isEmpty)
        let before = session.unreadOverviewRefreshKey
        let invalidated = expectation(description: "Inbox observes newly eligible rooms")
        withObservationTracking {
            _ = session.unreadOverviewRefreshKey
        } onChange: { invalidated.fulfill() }

        sample.port.releaseTopology()
        _ = await discovery.value
        let hydrated = await session.hydrateInbox()
        XCTAssertTrue(hydrated)
        await fulfillment(of: [invalidated], timeout: 1)
        let discovered = session.unreadOverviewRefreshKey
        XCTAssertNotEqual(discovered, before)

        sample.port.historyPages = [page([archived("New message", id: "new", age: 20)])]
        await session.refreshUnreadOverview()
        XCTAssertEqual(session.unreadOverview.groups.first?.messages.map(\.id), ["new"])
        session.handle(.inboxPush(entry(unread: 1, latest: "next", updated: 22)))
        XCTAssertNotEqual(session.unreadOverviewRefreshKey, discovered)
    }

    func testClosedGalleryDoesNotProjectItems() throws {
        let sample = emptyInbox()
        let item = TimelineItem(
            id: "gallery", conversation: .room(SampleSession.general), isMine: false,
            message: archived("Photo", id: "gallery", age: 20), body: "Photo"
        )
        var projections = 0
        func items() -> [TimelineItem] {
            projections += 1
            return [item]
        }
        let closed = GalleryProjectionHost(selection: nil, items: items)
        XCTAssertNotNil(renderHuddle(sample.host(closed), theme: .daylight, width: 375))
        XCTAssertEqual(projections, 0)

        let source = MediaGallery.Source.inline(try XCTUnwrap(URL(string: "https://waddle.test/photo.png")))
        let opened = GalleryProjectionHost(selection: .init(row: item.presentationID, source: source), items: items)
        XCTAssertNotNil(renderHuddle(sample.host(opened), theme: .daylight, width: 375))
        XCTAssertGreaterThan(projections, 0)
    }

    func testDimensionedAttachmentFitsTheProposedColumn() throws {
        let file = SharedFile(
            url: URL(fileURLWithPath: "/dev/null"),
            mediaType: "image/jpeg", width: 1200, height: 600, disposition: .inline
        )
        let probe = AttachmentSizeProbe()
        let view = MessageImageAttachment(file: file, open: {})
        XCTAssertNotNil(renderHuddle(MeasureAttachment(probe: probe) { view }, theme: .daylight, width: 375))
        XCTAssertEqual(probe.size, CGSize(width: 253, height: 126.5))

        let image = try XCTUnwrap(NSImage(data: InboxImageProtocol.landscape))
        let decrypted = DecryptedImageAttachment(
            file: file, image: Image(nsImage: image), animatedData: nil, isSticker: false, open: {}
        )
        let decryptedProbe = AttachmentSizeProbe()
        XCTAssertNotNil(renderHuddle(MeasureAttachment(probe: decryptedProbe) { decrypted }, theme: .daylight, width: 375))
        XCTAssertEqual(decryptedProbe.size, CGSize(width: 253, height: 126.5))
    }

    func testCompactThreadLandscape() async throws {
        guard #available(macOS 27, *) else { throw XCTSkip("The test fixture uses AsyncImage's session override.") }
        let sample = emptyInbox()
        var reply = archived("The view from the ridge.", id: "landscape", age: 60)
        reply.thread = "release"
        reply.sharedFiles = [SharedFile(
            url: try XCTUnwrap(URL(string: "https://media.inbox.test/landscape.png")),
            name: "landscape.png", mediaType: "image/png", width: 1200, height: 600, disposition: .inline
        )]
        sample.port.inbox = [threadEntry(latest: "landscape")]
        sample.port.threadPages["release"] = page([reply])
        await sample.coordinator.reloadUnreadOverview()
        let item = try XCTUnwrap(sample.coordinator.unreadOverview.groups.first?.threads.first?.messages.first)
        sample.coordinator.loadRemoteMedia(for: item)

        InboxImageProtocol.reset()
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [InboxImageProtocol.self]
        let session = URLSession(configuration: configuration)
        defer { session.invalidateAndCancel() }
        try await assertScreenSnapshot(
            of: sample.host(NavigationStack {
                InboxScreen(style: .phone).scrollIndicators(.hidden).asyncImageURLSession(session)
            }),
            size: CGSize(width: 375, height: 480)
        )
        XCTAssertTrue(InboxImageProtocol.requests.contains("landscape.png"))
    }

    func testLongPostAndManyAttachmentsOnlyLoadVisibleMedia() async throws {
        let sample = emptyInbox()
        let first = try imageMessage("Visible image", id: "visible", age: 90, imageCount: 1)
        let long = try imageMessage(
            (1...240).map { "Release note \($0)" }.joined(separator: "\n"),
            id: "long", age: 60, imageCount: 1
        )
        let last = try imageMessage("More photos", id: "photos", age: 30, imageCount: 12)
        sample.port.inbox = [entry(unread: 3, latest: "photos")]
        sample.port.historyPages = [page([first, long, last])]
        await sample.coordinator.reloadUnreadOverview()
        let items = try XCTUnwrap(sample.coordinator.unreadOverview.groups.first?.messages)
        XCTAssertEqual(items[1].body.components(separatedBy: "\n").count, 240)
        for item in items { sample.coordinator.loadRemoteMedia(for: item) }

        InboxImageProtocol.reset()
        XCTAssertTrue(URLProtocol.registerClass(InboxImageProtocol.self))
        defer { URLProtocol.unregisterClass(InboxImageProtocol.self) }
        let scroll = InboxScrollProbe()
        let view = ScrollViewReader { proxy in
            InboxScreen(style: .phone)
                .scrollIndicators(.hidden)
                .onAppear { scroll.go = { proxy.scrollTo($0, anchor: .top) } }
        }
        let window = NSWindow(
            contentRect: CGRect(x: -20_000, y: -20_000, width: 480, height: 420), styleMask: [.titled],
            backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: sample.host(view).frame(width: 480, height: 420))
        window.orderFrontRegardless()
        defer { window.close() }

        try await waitForImage("visible-0.gif")
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(InboxImageProtocol.requests, ["visible-0.gif"])
        try XCTUnwrap(scroll.go)(items[2].presentationID)
        try await waitForImage("photos-0.gif")
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertFalse(InboxImageProtocol.requests.contains("photos-11.gif"))
    }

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
            of: sample.host(NavigationStack { InboxScreen(style: .sidebar).scrollIndicators(.hidden) }),
            size: CGSize(width: 640, height: height), precision: precision, testName: testName, line: line
        )
    }

    private func entry(unread: Int, latest: String, updated: Int64 = 20) -> InboxEntry {
        InboxEntry(partner: SampleSession.general, kind: .room, lastStanzaID: latest, lastUpdated: updated, unread: unread, preview: nil)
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

    private func imageMessage(_ body: String, id: String, age: TimeInterval, imageCount: Int) throws -> WireMessage {
        var message = archived(body, id: id, age: age)
        message.sharedFiles = try (0..<imageCount).map { index in
            SharedFile(
                url: try XCTUnwrap(URL(string: "https://media.inbox.test/\(id)-\(index).gif")),
                mediaType: "image/gif", width: 360, height: 240, disposition: .inline
            )
        }
        return message
    }

    private func waitForImage(_ image: String) async throws {
        for _ in 0..<80 where !InboxImageProtocol.requests.contains(image) {
            try await Task.sleep(for: .milliseconds(20))
        }
        XCTAssertTrue(InboxImageProtocol.requests.contains(image))
    }

    private func page(_ messages: [WireMessage]) -> ArchivePage {
        ArchivePage(messages: messages, first: messages.first?.identity.stanzaID?.id, isComplete: true)
    }
}

private final class InboxScrollProbe {
    var go: ((String) -> Void)?
}

private final class InboxImageProtocol: URLProtocol {
    private static let lock = NSLock()
    private static var requested: Set<String> = []

    static var requests: Set<String> { lock.withLock { requested } }
    static func reset() { lock.withLock { requested.removeAll() } }

    override class func canInit(with request: URLRequest) -> Bool {
        request.url?.host == "media.inbox.test"
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let url = request.url else { return }
        let isLandscape = url.pathExtension == "png"
        let response = HTTPURLResponse(
            url: url, statusCode: 200, httpVersion: nil,
            headerFields: ["Content-Type": isLandscape ? "image/png" : "image/gif"]
        )!
        _ = Self.lock.withLock { Self.requested.insert(url.lastPathComponent) }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: isLandscape ? Self.landscape : Self.pixel)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}

    private static let pixel = Data(base64Encoded: "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")!
    static let landscape = Data(base64Encoded: """
        iVBORw0KGgoAAAANSUhEUgAAAGAAAAAwCAIAAABhdOiYAAABcElEQVR42u3QR07EQBCF4XcVthyGJQdAYsWaG5CHnAaGdAtyzjnc4N0E
        LLVkoWFUuO3utlUq6ZNmNq6q/jG2TyPA+AGNABOHNAJMHtEIMHVMI8D0CdX7Zrv0t5g5pVZZl798h6B1RpV61nG85mD2nCoJgbzmYO6
        CKgmBvOZg/pL6CHWc4qOwcEWVhDpec7B4TZWEQF5zsHRDlYRAXnOwfEutetbxHYKVO2o1MNpysi7uT4khWL2nMnkXQfFpWHtgbL8vS7
        OloCJjsf7ISP69L9miKjeg/cTgvE5MtqjcDdh4ZkBVrky2yGs7Nl8YRKhDky0quB2dV1YX6dwEK+SlGWy9saJkp6eUvw7b7yxNZZqce
        yN2PlhOld39wyO+6soE97P7yeKSRWlCLHTt2/uioN4u6UtlKxBpX9QuUWN1jUXAfemjhDpeGIXmvKqZLJAFskAWqNZAfYNDRmCBLJA
        FskAWyAJZIAtkgYwFskAWKL0ft8pyTnszct4AAAAASUVORK5CYII=
        """, options: .ignoreUnknownCharacters)!
}

private struct GalleryProjectionHost: View {
    let selection: MediaGallery.Image.ID?
    let items: () -> [TimelineItem]

    var body: some View {
        Color.clear.frame(height: 20)
            .modifier(MediaGalleryPresentation(selection: .constant(selection), items: items()))
    }
}

private final class AttachmentSizeProbe {
    var size = CGSize.zero
}

private struct MeasureAttachment: Layout {
    let probe: AttachmentSizeProbe

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let size = subviews[0].sizeThatFits(ProposedViewSize(width: 253, height: nil))
        probe.size = size
        return size
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews[0].place(at: bounds.origin, proposal: ProposedViewSize(bounds.size))
    }
}
#endif
