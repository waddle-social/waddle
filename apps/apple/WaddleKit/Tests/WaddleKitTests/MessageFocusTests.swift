import Testing
import WaddleKit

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
}
