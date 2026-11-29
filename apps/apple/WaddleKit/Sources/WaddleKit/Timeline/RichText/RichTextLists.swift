/// Finds the composer’s plain list markers while keeping scalar ranges in the displayed body.
enum RichTextLists {
    private struct PendingItem {
        let marker: RichListItem.Marker
        let indentation: Int
        let sourceLine: Range<Int>
        let continuationColumn: Int
        var text: [Range<Int>]
    }

    static func blocks(
        _ scalars: [Unicode.Scalar], in range: Range<Int>, inlineCode: [Range<Int>],
        render: ([Range<Int>]) -> [RichSegment]
    ) -> [RichBlock] {
        let draft = ComposerDraftLines(Array(scalars[range]))
        let syntax = ComposerListLines(draft)
        let startsOnLine = range.lowerBound == 0 || scalars[range.lowerBound - 1] == "\n"
        var blocks: [RichBlock] = []
        var paragraph: Range<Int>?
        var items: [RichListItem] = []
        var current: PendingItem?

        func absolute(_ local: Range<Int>) -> Range<Int> {
            (range.lowerBound + local.lowerBound)..<(range.lowerBound + local.upperBound)
        }

        func appendParagraph(_ line: Range<Int>) {
            guard !line.isEmpty else { return }
            paragraph = (paragraph?.lowerBound ?? line.lowerBound)..<line.upperBound
        }

        func finishParagraph() {
            guard let pending = paragraph else { return }
            let segments = render([pending])
            if !segments.isEmpty { blocks.append(.paragraph(segments)) }
            paragraph = nil
        }

        func finishItem() {
            guard let item = current else { return }
            items.append(RichListItem(marker: item.marker, indentation: item.indentation, segments: render(item.text)))
            current = nil
        }

        func finishList() {
            guard let item = current else { return }
            // A single unannotated line can be prose, such as "2024. A year in review".
            if items.isEmpty, item.text.count == 1 {
                appendParagraph(item.sourceLine)
                current = nil
                return
            }
            finishParagraph()
            finishItem()
            blocks.append(.list(items))
            items.removeAll()
        }

        for (index, line) in draft.lines.enumerated() {
            let start = line.content.lowerBound
            let end = line.content.upperBound
            let parsed = syntax.lines[index]
            if index > 0 || startsOnLine, parsed.quoteEnd == start, let item = parsed.item,
               !inlineCode.contains(where: { $0.overlaps(absolute(item.marker)) }) {
                finishItem()
                let marker: RichListItem.Marker = item.number == nil
                    ? .bullet
                    : .number(draft.text(in: item.marker.lowerBound..<(item.marker.upperBound - 2)))
                current = PendingItem(
                    marker: marker, indentation: item.marker.lowerBound - start,
                    sourceLine: absolute(line.content), continuationColumn: item.marker.upperBound - start,
                    text: [absolute(item.marker.upperBound..<end)]
                )
            } else if let column = current?.continuationColumn, !syntax.fenced.contains(index),
                      start + column < end,
                      draft.scalars[start..<(start + column)].allSatisfy({ $0 == " " }),
                      draft.scalars[(start + column)..<end].contains(where: { $0 != " " }) {
                // Retain the LF but omit the CR and structural indentation.
                current?.text.append(absolute((start - 1)..<start))
                current?.text.append(absolute((start + column)..<end))
            } else {
                finishList()
                appendParagraph(absolute(line.content))
            }
        }
        finishList()
        finishParagraph()
        return blocks
    }
}
