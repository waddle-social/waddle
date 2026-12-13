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

        let source = try EncryptedUpload(sealing: InboxImageProtocol.landscape).source(at: file.url)
        let pending = EncryptedAttachmentView(
            file: file, source: source, kind: .image, isSticker: false, openRequested: .constant(false)
        )
        let pendingProbe = AttachmentSizeProbe()
        let live = MeasureAttachment(probe: pendingProbe) { pending }.environment(\.messageMediaLoading, .liveTimeline)
        XCTAssertNotNil(renderHuddle(live, theme: .daylight, width: 375))
        XCTAssertEqual(pendingProbe.size, decryptedProbe.size)
    }

    func testLivePhotoReleasesDecryptedBytesAndOpensAgainFromTheMenu() async throws {
        let upload = try EncryptedUpload(sealing: InboxImageProtocol.landscape)
        let url = try XCTUnwrap(URL(string: "https://media.inbox.test/photo.enc"))
        let file = SharedFile(url: url, mediaType: "image/png", width: 1200, height: 600, disposition: .inline)
        let model = EncryptedAttachmentModel(file: file, source: upload.source(at: url))
        await model.loadImage { _, _ in upload.ciphertext }
        guard case .decrypted = model.phase else { return XCTFail("Expected the decrypted photo") }

        model.releaseImage()
        guard case .loading = model.phase else { return XCTFail("The row still holds the photo") }
        await model.requestOpen()
        XCTAssertTrue(model.openWhenLoaded)
        await model.loadImage { _, _ in upload.ciphertext }
        let preview = try XCTUnwrap(model.previewURL)
        defer { DecryptedFileStore.remove(preview) }
        model.releaseImage()
        XCTAssertEqual(try Data(contentsOf: preview), InboxImageProtocol.landscape)
        XCTAssertEqual(model.previewURL, preview)
    }

    func testCompactThreadLandscape() async throws {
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

        let session = InboxImageProtocol.makeSession()
        defer { session.invalidateAndCancel() }
        try await assertScreenSnapshot(
            of: sample.host(NavigationStack {
                InboxScreen(style: .phone).scrollIndicators(.hidden)
            }).environment(\.remoteImageStore, RemoteImageStore(session: session)),
            size: CGSize(width: 375, height: 480)
        )
        XCTAssertTrue(InboxImageProtocol.requests.contains("landscape.png"))
    }

    func testURLOnlyGIFReleasesItsPlayerWithoutMovingTheTimeline() throws {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [PerformanceImageProtocol.self]
        let session = URLSession(configuration: configuration)
        defer { session.invalidateAndCancel() }
        let url = PerformanceImageProtocol.file.url.deletingLastPathComponent().appendingPathComponent("landscape.gif")
        let content = VStack(spacing: 0) {
            MessageImageAttachment(file: MessageContent.inlineImageFile(url), open: {})
                .frame(width: 200)
            Color.clear.frame(height: 2_000)
        }
        .environment(\.messageMediaLoading, .liveTimeline)
        .environment(\.remoteImageStore, RemoteImageStore(session: session))

        func hasPlayer(_ view: NSView) -> Bool {
            view is PassthroughImageView || view.subviews.contains(where: hasPlayer)
        }

        try HostedSplitShell.withScrollWindow(content) { view, scroll in
            XCTAssertTrue(HostedSplitShell.settleLayout(of: view) { hasPlayer(view) })
            let height = scroll.contentView.documentRect.height
            XCTAssertEqual(height, 2_150, accuracy: 1, "The 480 × 360 GIF fits the 200-point column")
            HostedSplitShell.scrollTimeline(scroll, to: .bottom)
            XCTAssertTrue(HostedSplitShell.settleLayout(of: view) { true })
            XCTAssertFalse(hasPlayer(view))
            XCTAssertEqual(scroll.contentView.documentRect.height, height, accuracy: 1)
            HostedSplitShell.scrollTimeline(scroll, to: .top)
            XCTAssertTrue(HostedSplitShell.settleLayout(of: view) { hasPlayer(view) })
            XCTAssertEqual(scroll.contentView.documentRect.height, height, accuracy: 1)
        }
    }

    func testVisibleInboxImageLoads() async throws {
        let sample = emptyInbox()
        let url = try XCTUnwrap(URL(string: "https://media.inbox.test/visible.gif"))
        var message = archived("Visible image", id: "visible", age: 90)
        message.sharedFiles = [
            SharedFile(url: url, mediaType: "image/gif", width: 120, height: 80, disposition: .inline)
        ]
        sample.port.inbox = [entry(unread: 1, latest: "visible")]
        sample.port.historyPages = [page([message])]
        await sample.coordinator.reloadUnreadOverview()
        let item = try XCTUnwrap(sample.coordinator.unreadOverview.groups.first?.messages.first)
        sample.coordinator.loadRemoteMedia(for: item)

        let session = InboxImageProtocol.makeSession()
        defer { session.invalidateAndCancel() }
        let store = RemoteImageStore(session: session)
        let size = CGSize(width: 480, height: 420)
        let view = sample.host(InboxScreen(style: .phone).scrollIndicators(.hidden))
            .environment(\.remoteImageStore, store)
            .frame(width: size.width, height: size.height)
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size), styleMask: [.titled],
            backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: view)
        defer { window.close() }
        window.setContentSize(size)
        placeOffScreen(window)
        // Draw the fitted Inbox explicitly so realization doesn't depend on a display pass.
        let content = try XCTUnwrap(window.contentView)
        content.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(content.bitmapImageRepForCachingDisplay(in: content.bounds))
        content.cacheDisplay(in: content.bounds, to: bitmap)

        let loaded = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in store.cached(url) != nil }, object: nil)
        loaded.expectationDescription = "Inbox downloads the visible image"
        await fulfillment(of: [loaded], timeout: 30)
    }

    func testDiscussions() async throws {
        let sample = emptyInbox()
        let rows = [
            Discussion(partner: SampleSession.general, threadID: "release", title: "Release checklist",
                       author: "Jo", lastActivity: nil, unread: 3, replyCount: 8, call: nil),
            Discussion(partner: SampleSession.design, threadID: "art", title: "New identity drafts",
                       author: "Sam", lastActivity: nil, unread: 0, replyCount: 1, call: nil),
        ]
        let page = DiscussionPage(entries: rows, total: 8, unreadThreads: 1, nextCursor: "more")
        sample.port.discussionPages = [.success(page), .success(page)]
        try await assertScreenSnapshot(
            of: sample.host(NavigationStack { DiscussionsView(style: .sidebar).scrollIndicators(.hidden) }),
            size: CGSize(width: 640, height: 480), clearsKeyboardFocus: true
        )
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

    private func page(_ messages: [WireMessage]) -> ArchivePage {
        ArchivePage(messages: messages, first: messages.first?.identity.stanzaID?.id, isComplete: true)
    }
}

private final class InboxImageProtocol: URLProtocol {
    private static let lock = NSLock()
    private static var requested: Set<String> = []

    static var requests: Set<String> { lock.withLock { requested } }

    static func makeSession() -> URLSession {
        lock.withLock { requested.removeAll() }
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [InboxImageProtocol.self]
        return URLSession(configuration: configuration)
    }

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
