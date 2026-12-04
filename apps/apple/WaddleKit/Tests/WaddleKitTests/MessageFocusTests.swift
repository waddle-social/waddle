import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Message focus")
struct MessageFocusTests {
    @Test(arguments: [false, true])
    func startsAtTheNewestMessageAndClampsInDisplayOrder(newestFirst: Bool) {
        var focus = MessageFocus()
        focus.update(rows: newestFirst ? ["new", "middle", "old"] : ["old", "middle", "new"], newestFirst: newestFirst)

        focus.move(.up)
        #expect(focus.id == "new")
        let older: MessageFocus.Direction = newestFirst ? .down : .up
        focus.move(older)
        #expect(focus.id == "middle")
        focus.move(older)
        focus.move(older)
        #expect(focus.id == "old")
    }

    @Test func arrivalsAndRemovalsKeepFocusByIdentity() {
        var focus = MessageFocus()
        focus.update(rows: ["a", "b", "c"], newestFirst: false)
        focus.move(.up)
        focus.move(.up)
        focus.update(rows: ["older", "b", "c", "new"], newestFirst: false)
        #expect(focus.id == "b")
        focus.update(rows: ["older", "c", "new"], newestFirst: false)
        #expect(focus.id == "c")
        focus.update(rows: ["older"], newestFirst: false)
        #expect(focus.id == "older")
        focus.update(rows: [], newestFirst: false)
        #expect(focus.id == nil)
    }

    @Test func clearingLeavesRowsAvailableForTheNextKey() {
        var focus = MessageFocus()
        focus.move(.down)
        #expect(focus.id == nil)
        focus.update(rows: ["a", "b"], newestFirst: false)
        focus.move(.down)
        focus.clear()
        #expect(focus.id == nil)
        focus.update(rows: ["a", "b", "c"], newestFirst: false)
        #expect(focus.id == nil)
        focus.move(.down)
        #expect(focus.id == "c")
    }

    @MainActor
    @Test(arguments: [false, true])
    func aClampedMoveCrossesMoreThanTheThresholdOfCallAnnouncements(newestFirst: Bool) {
        let calls = (0..<22).map { row("call-\($0)", isCall: true) }
        let timeline = makeTimeline([row("older")] + calls + [row("middle"), row("newest")])
        let window = 2..<timeline.feedIndex.count
        let rows = timeline.feedItems(in: window).compactMap { MessageFocus.rowID(for: $0) }
        #expect(rows == ["middle", "newest"])
        let older: MessageFocus.Direction = newestFirst ? .down : .up
        let newer: MessageFocus.Direction = newestFirst ? .up : .down
        var focus = MessageFocus()
        focus.update(rows: newestFirst ? Array(rows.reversed()) : rows, newestFirst: newestFirst)

        #expect(focus.move(older) == true)
        #expect(focus.move(older) == true)
        #expect(focus.id == "middle")
        let handled = focus.move(older) { direction in
            #expect(direction == .older)
            guard let id = MessageFocus.rowID(beyond: window, direction: direction, in: timeline) else { return nil }
            return (id, newestFirst ? ["middle", "older"] : ["older", "middle"])
        }
        #expect(handled)
        #expect(focus.id == "older")
        #expect(focus.move(newer) == true)
        #expect(focus.id == "middle")
    }

    @MainActor
    @Test(arguments: [false, true])
    func anAllCallWindowFindsTheNearestEligibleRowInTheRequestedDirection(newestFirst: Bool) {
        let timeline = makeTimeline([
            row("oldest"), row("older"), row("call-1", isCall: true), row("call-2", isCall: true),
            row("newer"), row("newest"),
        ])
        let window = 2..<4
        let rows = timeline.feedItems(in: window).compactMap { MessageFocus.rowID(for: $0) }
        #expect(rows.isEmpty)
        let older: MessageFocus.Direction = newestFirst ? .down : .up
        let newer: MessageFocus.Direction = newestFirst ? .up : .down
        var focus = MessageFocus()
        focus.update(rows: rows, newestFirst: newestFirst)
        let destination: MessageFocus.WindowMove = { direction in
            guard let id = MessageFocus.rowID(beyond: window, direction: direction, in: timeline) else { return nil }
            return (id, [id])
        }

        #expect(focus.move(older, beyondWindow: destination) == true)
        #expect(focus.id == "older")
        focus.clear()
        focus.update(rows: rows, newestFirst: newestFirst)
        #expect(focus.move(newer, beyondWindow: destination) == true)
        #expect(focus.id == "newer")
    }

    @MainActor
    @Test func noEligibleRowBeyondTheWindowStillHandlesTheMoveWithACursor() {
        let timeline = makeTimeline([row("call", isCall: true), row("latest")])
        var focus = MessageFocus()
        focus.update(rows: ["latest"], newestFirst: false)
        #expect(focus.move(.up) == true)
        let handled = focus.move(.up) { direction in
            #expect(MessageFocus.rowID(beyond: 1..<2, direction: direction, in: timeline) == nil)
            return nil
        }
        #expect(handled)
        #expect(focus.id == "latest")

        focus.clear()
        focus.update(rows: [], newestFirst: false)
        let emptyHandled = focus.move(.up) { direction in
            #expect(MessageFocus.rowID(beyond: 0..<1, direction: direction, in: timeline) == nil)
            return nil
        }
        #expect(!emptyHandled)
        #expect(focus.id == nil)
    }

    @Test func aRetractedCallAnnouncementIsKeyboardEligible() {
        var call = row("call", isCall: true)
        #expect(MessageFocus.rowID(for: call) == nil)
        call.tombstone = .retracted
        #expect(MessageFocus.rowID(for: call) == "call")
    }

    @MainActor
    private func makeTimeline(_ rows: [TimelineItem]) -> ConversationTimeline {
        let timeline = ConversationTimeline(conversation: roomConversation)
        timeline.publish(rows)
        return timeline
    }

    private func row(_ id: String, isCall: Bool = false) -> TimelineItem {
        var message = roomMessage(id, from: "bob", stanzaID: id)
        if isCall {
            message.from = jid(room.description)
            message.thread = id
            message.callThread = CallThreadAnchor(kind: .room, hasVideo: false)
        }
        return TimelineItem(
            id: id, presentationID: id, conversation: roomConversation, isMine: false,
            message: message, body: id
        )
    }
}
