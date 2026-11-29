import Testing
import WaddleKit
@testable import WaddleKitTestSupport

struct RichTextListTests {
    @Test func plainMarkersMakeAListBlockBetweenParagraphs() {
        let blocks = layout("Bring these:\n\n- Gloves\n- Boots\n\nSee you outside.")
        #expect(blocks == [
            .paragraph([text("Bring these:")]),
            .list([item("Gloves"), item("Boots")]),
            .paragraph([text("See you outside.")]),
        ])
    }

    @Test func indentedContinuationsStayInTheirItems() {
        let blocks = layout("- Long first line\r\n  that continues here.\r\n- Second item")
        #expect(blocks == [.list([
            RichListItem(marker: .bullet, indentation: 0, segments: [text("Long first line"), text("\n"), text("that continues here.")]),
            item("Second item"),
        ])])
    }

    @Test func nestedTextKeepsItsIndentationAndInlineStyles() {
        let body = "- Parent\n  + 🧤 child\n  * Other child\n- Sibling"
        let childStart = "- Parent\n  + ".unicodeScalars.count
        let span = MarkupSpan(kind: .bold, start: childStart, end: childStart + "🧤 child".unicodeScalars.count)
        #expect(layout(body, spans: [span]) == [.list([
            item("Parent"),
            RichListItem(marker: .bullet, indentation: 2, segments: [RichSegment(text: "🧤 child", styles: [.bold])]),
            item("Other child", indentation: 2),
            item("Sibling"),
        ])])
    }

    @Test func codeSpansProtectTheirMarkers() {
        let code = "- shell-flag\n12. literal"
        let codeStart = "- Before\n\n".unicodeScalars.count
        let codeSpan = MarkupSpan(kind: .codeBlock, start: codeStart, end: codeStart + code.unicodeScalars.count)
        #expect(layout("- Before\n\n\(code)\n\n- After", spans: [codeSpan]) == [
            .list([item("Before")]),
            .code(code),
            .list([item("After")]),
        ])
        let inlineCode = MarkupSpan(kind: .code, start: 0, end: 5)
        #expect(layout("- arg", spans: [inlineCode]) == [.paragraph([RichSegment(text: "- arg", styles: [.code])])])
    }

    @Test func literalFencesDoNotCreateListsInsideThem() {
        let fence = "```sh\n- shell-flag\n12. literal\n```"
        #expect(layout("\(fence)\n\n- After") == [.paragraph([text(fence)]), .list([item("After")])])
    }

    @Test func numbersKeepTheirAuthoredValuesAndMayBeNonconsecutive() {
        let large = "99999999999999999999"
        #expect(layout("9. Nine\n10. Ten\n4. Four\n\(large). Large") == [.list([
            item("Nine", marker: .number("9")),
            item("Ten", marker: .number("10")),
            item("Four", marker: .number("4")),
            item("Large", marker: .number(large)),
        ])])
        #expect(layout("3.14 is pi\n-5 is negative\n2.f is a label") == [
            .paragraph([text("3.14 is pi\n-5 is negative\n2.f is a label")]),
        ])
    }

    private func item(_ value: String, marker: RichListItem.Marker = .bullet, indentation: Int = 0) -> RichListItem {
        RichListItem(marker: marker, indentation: indentation, segments: [text(value)])
    }

    private func text(_ value: String) -> RichSegment {
        RichSegment(text: value, styles: [])
    }

    private func layout(_ body: String, spans: [MarkupSpan] = []) -> [RichBlock] {
        let room = bare("general@rooms.waddle.test")
        var message = WireMessage(
            type: .groupchat, from: room.with(resource: "jo"), to: nil,
            identity: MessageIdentity(messageID: "lists", originID: nil, stanzaID: nil, stanzaIDs: []), body: body
        )
        message.markupSpans = spans
        let item = TimelineItem(id: "lists", conversation: .room(room), isMine: false, message: message, body: body)
        return RichTextLayout.blocks(for: item, account: me)
    }
}
