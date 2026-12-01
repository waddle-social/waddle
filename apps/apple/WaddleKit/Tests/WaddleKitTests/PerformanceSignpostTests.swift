import Testing
import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct PerformanceSignpostTests {
    @Test func liveEventEmitsAnInterval() async {
        let recording = AsyncStream<PerformanceSignposts.Event>.makeStream()
        let port = FakePort()
        let session = SessionCoordinator(
            account: me, port: port,
            performanceSignposts: PerformanceSignposts { recording.continuation.yield($0) }
        )

        session.start()
        port.emit(.message(roomMessage("Live message", from: "bob", stanzaID: "live-1")))
        await eventually { session.timelines.timeline(for: roomConversation).items.count == 1 }
        recording.continuation.finish()
        await session.stop()

        var events: [PerformanceSignposts.Event] = []
        for await event in recording.stream where event == .begin(.handleLiveEvent) || event == .end(.handleLiveEvent) {
            events.append(event)
        }
        #expect(events == [.begin(.handleLiveEvent), .end(.handleLiveEvent)])
    }

    @Test func sendingEmitsAnIntervalAroundQueueing() async {
        let recording = AsyncStream<PerformanceSignposts.Event>.makeStream()
        let outbox = InMemoryOutboxStore()
        let session = SessionCoordinator(
            account: me, port: FakePort(), outboxStore: outbox,
            performanceSignposts: PerformanceSignposts { recording.continuation.yield($0) }
        )

        session.start()
        await session.send(Draft(text: "Queued message"), in: bobConversation)
        recording.continuation.finish()
        await session.stop()

        var events: [PerformanceSignposts.Event] = []
        for await event in recording.stream { events.append(event) }
        #expect(outbox.entries.count == 1)
        #expect(events == [
            .begin(.sendMessage), .begin(.timelinePublish), .end(.timelinePublish), .end(.sendMessage),
        ])
    }
}
