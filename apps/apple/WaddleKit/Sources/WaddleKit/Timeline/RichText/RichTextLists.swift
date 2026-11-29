/// Finds the composer’s plain list markers while keeping scalar ranges in the displayed body.
enum RichTextLists {
    private struct PendingItem {
        let marker: RichListItem.Marker
        let indentation: Int
        let sourceLine: Range<Int>
        let continuationColumn: Int
        var text: [Range<Int>]
    }

    private struct RangeCursor {
        private let ordered: [Range<Int>]
        private var next = 0
        private var furthestEnd = 0

        init(_ ranges: [Range<Int>]) {
            ordered = ranges.sorted { $0.lowerBound < $1.lowerBound }
        }

        mutating func endOfRangesStartingBefore(_ offset: Int) -> Int {
            while next < ordered.count, ordered[next].lowerBound < offset {
                furthestEnd = max(furthestEnd, ordered[next].upperBound)
                next += 1
            }
            return furthestEnd
        }
    }

    static func blocks(
        _ scalars: [Unicode.Scalar], in range: Range<Int>, inlineCode: [Range<Int>], labelledMentions: [Range<Int>],
        render: ([Range<Int>]) -> [RichSegment]
    ) -> [RichBlock] {
        let draft = ComposerDraftLines(Array(scalars[range]), fenceClosing: .markdown)
        let syntax = ComposerListLines(draft)
        let startsOnLine = range.lowerBound == 0 || scalars[range.lowerBound - 1] == "\n"
        var blocks: [RichBlock] = []
        var paragraph: Range<Int>?
        var items: [RichListItem] = []
        var current: PendingItem?
        var blankContinuations: [Range<Int>] = []
        var code = RangeCursor(inlineCode)
        var mentions = RangeCursor(labelledMentions)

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
            // Render the leading prose first so the style cursor moves forward.
            finishParagraph()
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
            finishItem()
            blocks.append(.list(items))
            items.removeAll()
        }

        func finishListBeforeBlankContinuations() {
            finishList()
            for line in blankContinuations { appendParagraph(line) }
            blankContinuations.removeAll(keepingCapacity: true)
        }

        for (index, line) in draft.lines.enumerated() {
            let start = line.content.lowerBound
            let end = line.content.upperBound
            let parsed = syntax.lines[index]
            var markerIsInsideMention = false
            if index > 0 || startsOnLine, parsed.quoteEnd == start, let item = parsed.item {
                let markerRange = absolute(item.marker)
                // A marker inside a mention from the previous line belongs to
                // that mention. Keep it with the item so its label is projected once.
                markerIsInsideMention = mentions.endOfRangesStartingBefore(range.lowerBound + start)
                    > markerRange.lowerBound
                if !markerIsInsideMention,
                   code.endOfRangesStartingBefore(markerRange.upperBound) <= markerRange.lowerBound {
                    if !blankContinuations.isEmpty { finishListBeforeBlankContinuations() }
                    finishItem()
                    let marker: RichListItem.Marker = item.number == nil
                        ? .bullet
                        : .number(draft.text(in: item.marker.lowerBound..<(item.marker.upperBound - 2)))
                    current = PendingItem(
                        marker: marker, indentation: item.marker.lowerBound - start,
                        sourceLine: absolute(line.content), continuationColumn: item.marker.upperBound - start,
                        text: [absolute(item.marker.upperBound..<end)]
                    )
                    continue
                }
            }
            if let column = current?.continuationColumn, !syntax.fenced.contains(index) {
                let textStart = markerIsInsideMention ? start : start + column
                if textStart <= end, draft.scalars[start..<textStart].allSatisfy({ $0 == " " }) {
                    let lineText = draft.scalars[textStart..<end]
                    if lineText.allSatisfy({ $0 == " " }) {
                        blankContinuations.append(absolute(line.content))
                    } else {
                        // Keep hard breaks once a nonblank continuation confirms them.
                        for blank in blankContinuations {
                            current?.text.append((blank.lowerBound - 1)..<blank.lowerBound)
                        }
                        blankContinuations.removeAll(keepingCapacity: true)
                        current?.text.append(absolute((start - 1)..<start))
                        current?.text.append(absolute(textStart..<end))
                    }
                    continue
                }
            }
            finishListBeforeBlankContinuations()
            appendParagraph(absolute(line.content))
        }
        finishListBeforeBlankContinuations()
        finishParagraph()
        return blocks
    }
}
