import Testing
import WaddleKit
@testable import WaddleKitTestSupport

struct RichTextListTests {
    @Test func plainMarkersMakeAListBlockBetweenParagraphs() {
        let heading = "Bring these:"
        let bold = MarkupSpan(kind: .bold, start: 0, end: heading.unicodeScalars.count)
        let blocks = layout("\(heading)\n\n- Gloves\n- Boots\n\nSee you outside.", spans: [bold])
        #expect(blocks == [
            .paragraph([RichSegment(text: heading, styles: [.bold])]),
            .list([item("Gloves"), item("Boots")]),
            .paragraph([text("See you outside.")]),
        ])
    }

    @Test func indentedContinuationsStayInTheirItems() {
        let blocks = layout("- Long first line\r\n  that continues here.\r\n- Second item")
        #expect(blocks == [.list([
            item("Long first line\nthat continues here."),
            item("Second item"),
        ])])
    }

    @Test func consecutiveWebHardBreaksStayInTheirListItem() {
        #expect(layout("- first\n  \n  more\n- second") == [
            .list([item("first\n\nmore"), item("second")]),
        ])
        #expect(layout("- first\n  \n  \n  more") == [
            .list([item("first\n\n\nmore")]),
        ])
        #expect(layout("- first\n  \n- second") == [
            .paragraph([text("- first\n  \n- second")]),
        ])
    }

    @Test func manyListMarkersAndInlineSpansKeepTheirOwnStyles() throws {
        let count = 5_000
        let line = "- code 😀\n"
        let stride = line.unicodeScalars.count
        let body = String(repeating: line, count: count) + "- last"
        var spans = (0..<count).reversed().map {
            let start = $0 * stride + 2
            return MarkupSpan(kind: .code, start: start, end: start + 4)
        }
        // An overlapping range stays active past the shorter code spans.
        spans.append(MarkupSpan(kind: .bold, start: 2, end: 2 * stride + 8))
        let blocks = layout(body, spans: spans)
        guard case let .list(items) = try #require(blocks.first) else {
            Issue.record("Expected a list block")
            return
        }
        #expect(blocks.count == 1)
        #expect(items.count == count + 1)
        #expect(items.prefix(3).allSatisfy {
            $0.segments == [RichSegment(text: "code", styles: [.code, .bold]), RichSegment(text: " 😀", styles: [.bold])]
        })
        #expect(items.dropFirst(3).dropLast().allSatisfy {
            $0.segments == [RichSegment(text: "code", styles: [.code]), text(" 😀")]
        })
        #expect(items.last == item("last"))
    }

    @Test func thousandsOfContinuationsStayInOneItem() throws {
        let continuations = String(repeating: "\n  x", count: 5_000)
        let blocks = layout("- x\(continuations)\n- Next item")
        #expect(blocks.count == 1)
        guard case let .list(items) = try #require(blocks.first) else {
            Issue.record("Expected a list block")
            return
        }
        let first = try #require(items.first)
        #expect(first.segments.count == 1)
        #expect(first.segments.map(\.text).joined() == "x" + String(repeating: "\nx", count: 5_000))
        #expect(Array(items.dropFirst()) == [item("Next item")])
    }

    @Test(arguments: ["2024. A year in review", "- 5 °C"])
    func singleLineProseKeepsItsLiteralPrefix(body: String) {
        #expect(layout(body) == [.paragraph([text(body)])])
    }

    @Test func aMentionAcrossAContinuationRendersOncePerReference() {
        let ada = bare("ada@waddle.test")
        let first = "@Ada\r\n  Lovelace"
        let second = "@Ada"
        let body = "- \(first) met \(second)."
        let next = "- \(first) met ".unicodeScalars.count
        let references = [
            Reference(kind: .mention, uri: "xmpp:\(ada)", begin: 2, end: 2 + first.unicodeScalars.count),
            Reference(kind: .mention, uri: "xmpp:\(ada)", begin: next, end: next + second.unicodeScalars.count),
        ]
        let mention = RichSegment(text: "@Ada Lovelace", styles: [.mention(.someone, label: "@Ada Lovelace")])
        #expect(layout(body, references: references, names: [ada: "Ada Lovelace"]) == [
            .list([RichListItem(marker: .bullet, indentation: 0, segments: [mention, text(" met "), mention, text(".")])]),
        ])
    }

    @Test func aMentionAcrossListItemsRendersOncePerReference() {
        let ada = bare("ada@waddle.test")
        let body = "- @Ada\n- Lovelace"
        let mention = Reference(kind: .mention, uri: "xmpp:\(ada)", begin: 2, end: body.unicodeScalars.count)
        let blocks = layout(body, references: [mention], names: [ada: "Ada Lovelace"])
        let label = RichSegment(text: "@Ada Lovelace", styles: [.mention(.someone, label: "@Ada Lovelace")])
        #expect(blocks == [
            .list([RichListItem(marker: .bullet, indentation: 0, segments: [label])]),
        ])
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
            .paragraph([text("- Before")]),
            .code(code),
            .paragraph([text("- After")]),
        ])
        let flags = "- arg\n- another"
        let inlineCode = MarkupSpan(kind: .code, start: 0, end: flags.unicodeScalars.count)
        #expect(layout(flags, spans: [inlineCode]) == [.paragraph([RichSegment(text: flags, styles: [.code])])])
    }

    @Test func literalFencesDoNotCreateListsInsideThem() {
        let fence = "```sh\n- shell-flag\n12. literal\n```"
        #expect(layout("\(fence)\n\n- After\n- Again") == [.paragraph([text(fence)]), .list([item("After"), item("Again")])])
    }

    @Test func aLongerWebFenceIgnoresAShorterBacktickLine() {
        let fence = "````sh\n- x\n- y\n```\n- z\n- w\n````"
        #expect(layout("\(fence)\n\n- After\n- Again") == [
            .paragraph([text(fence)]),
            .list([item("After"), item("Again")]),
        ])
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

    private func layout(
        _ body: String, spans: [MarkupSpan] = [], references: [Reference] = [], names: [BareJID: String] = [:]
    ) -> [RichBlock] {
        let room = bare("general@rooms.waddle.test")
        var message = WireMessage(
            type: .groupchat, from: room.with(resource: "jo"), to: nil,
            identity: MessageIdentity(messageID: "lists", originID: nil, stanzaID: nil, stanzaIDs: []), body: body
        )
        message.markupSpans = spans
        message.references = references
        let item = TimelineItem(id: "lists", conversation: .room(room), isMine: false, message: message, body: body)
        return RichTextLayout.blocks(for: item, account: me, mentionNames: names)
    }
}
