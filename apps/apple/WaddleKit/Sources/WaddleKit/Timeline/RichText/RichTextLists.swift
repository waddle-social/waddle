/// Finds the composer’s plain list markers while keeping scalar ranges in the displayed body.
enum RichTextLists {
    static func blocks(
        _ scalars: [Unicode.Scalar], in range: Range<Int>, inlineCode: [Range<Int>],
        render: (Range<Int>) -> [RichSegment]
    ) -> [RichBlock] {
        let draft = ComposerDraftLines(Array(scalars[range]))
        let syntax = ComposerListLines(draft)
        let startsOnLine = range.lowerBound == 0 || scalars[range.lowerBound - 1] == "\n"
        var blocks: [RichBlock] = []
        var paragraph: Range<Int>?
        var items: [RichListItem] = []
        var continuationColumn = 0

        func absolute(_ local: Range<Int>) -> Range<Int> {
            (range.lowerBound + local.lowerBound)..<(range.lowerBound + local.upperBound)
        }

        func finishParagraph() {
            guard let pending = paragraph else { return }
            let segments = render(pending)
            if !segments.isEmpty { blocks.append(.paragraph(segments)) }
            paragraph = nil
        }

        func finishList() {
            guard !items.isEmpty else { return }
            blocks.append(.list(items))
            items = []
        }

        for (index, line) in draft.lines.enumerated() {
            let start = line.content.lowerBound
            let end = line.content.upperBound
            let parsed = syntax.lines[index]
            if index > 0 || startsOnLine, parsed.quoteEnd == start, let item = parsed.item,
               !inlineCode.contains(where: { $0.overlaps(absolute(item.marker)) }) {
                finishParagraph()
                let marker: RichListItem.Marker = item.number == nil
                    ? .bullet
                    : .number(draft.text(in: item.marker.lowerBound..<(item.marker.upperBound - 2)))
                items.append(RichListItem(
                    marker: marker, indentation: item.marker.lowerBound - start,
                    segments: render(absolute(item.marker.upperBound..<end))
                ))
                continuationColumn = item.marker.upperBound - start
            } else if let last = items.last, !syntax.fenced.contains(index),
                      start + continuationColumn < end,
                      draft.scalars[start..<(start + continuationColumn)].allSatisfy({ $0 == " " }),
                      draft.scalars[(start + continuationColumn)..<end].contains(where: { $0 != " " }) {
                var segments = last.segments
                segments.append(RichSegment(text: "\n", styles: []))
                segments += render(absolute((start + continuationColumn)..<end))
                items[items.count - 1] = RichListItem(marker: last.marker, indentation: last.indentation, segments: segments)
            } else {
                finishList()
                if !line.content.isEmpty {
                    let text = absolute(line.content)
                    paragraph = (paragraph?.lowerBound ?? text.lowerBound)..<text.upperBound
                }
            }
        }
        finishParagraph()
        finishList()
        return blocks
    }
}
