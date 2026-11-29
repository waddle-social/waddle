typealias ComposerLineIndex = Int

/// A scalar-indexed view of the draft shared by formatting and Return.
struct ComposerDraftLines {
    enum FenceClosing {
        /// Draft commands accept a three-backtick closer even after a longer opener.
        case draft
        /// Web-authored Markdown uses a closer at least as long as the opener.
        case markdown

        func lengths(opening: Int) -> ClosedRange<Int> {
            switch self {
            case .draft: 3...3
            case .markdown: opening...Int.max
            }
        }
    }

    struct Line {
        let content: ComposerScalarRange
        let ending: ComposerScalarRange

        /// Send-time markup counts a retained CR as part of the line.
        var beforeLF: ComposerScalarRange {
            content.lowerBound..<(ending.isEmpty ? content.upperBound : ending.upperBound - 1)
        }
    }

    struct CodeBlock {
        let opening: ComposerLineIndex
        let closing: ComposerLineIndex

        var contentLines: Range<ComposerLineIndex> { (opening + 1)..<closing }
    }

    let scalars: Scalars
    let lines: [Line]
    let codeBlocks: [CodeBlock]

    init(_ scalars: Scalars, fenceClosing: FenceClosing = .draft) {
        self.scalars = scalars
        lines = Self.split(scalars)
        var blocks: [CodeBlock] = []
        var opening: (index: ComposerLineIndex, length: Int)?
        for (index, line) in lines.enumerated() {
            let text = scalars[line.content]
            if let open = opening {
                if closesMarkdownFence(text, lengths: fenceClosing.lengths(opening: open.length)) {
                    blocks.append(CodeBlock(opening: open.index, closing: index))
                    opening = nil
                }
            } else {
                let length = fenceLength(text)
                if length >= 3 { opening = (index, length) }
            }
        }
        codeBlocks = blocks
    }

    static func split(_ scalars: Scalars) -> [Line] {
        var lines: [Line] = []
        var start = 0
        for lf in scalars.indices where scalars[lf] == "\n" {
            let end = lf > start && scalars[lf - 1] == "\r" ? lf - 1 : lf
            lines.append(Line(content: start..<end, ending: end..<(lf + 1)))
            start = lf + 1
        }
        lines.append(Line(content: start..<scalars.endIndex, ending: scalars.endIndex..<scalars.endIndex))
        return lines
    }

    func line(at offset: Int) -> ComposerLineIndex {
        lines.lastIndex { $0.content.lowerBound <= offset } ?? 0
    }

    func touched(by range: ComposerScalarRange) -> ClosedRange<ComposerLineIndex> {
        line(at: range.lowerBound)...line(at: range.isEmpty ? range.upperBound : range.upperBound - 1)
    }

    func newline(at index: ComposerLineIndex) -> String {
        let ending = lines[index].ending
        if !ending.isEmpty { return text(in: ending) }
        if index > 0 { return text(in: lines[index - 1].ending) }
        return "\n"
    }

    func text(in range: ComposerScalarRange) -> String {
        String(String.UnicodeScalarView(scalars[range]))
    }

    func edit(_ changes: [ComposerDraftChange], selection: ComposerScalarRange) -> ComposerTextEdit {
        let changes = changes.sorted { $0.range.lowerBound < $1.range.lowerBound }
        var result = scalars
        for change in changes.reversed() {
            result.replaceSubrange(change.range, with: change.text.unicodeScalars)
        }
        return ComposerTextEdit(
            text: ComposerScalars.string(result),
            selection: map(selection.lowerBound, through: changes)..<map(selection.upperBound, through: changes),
            changes: changes
        )
    }

    /// A point in a marker lands after its replacement.
    private func map(_ point: Int, through changes: [ComposerDraftChange]) -> Int {
        var shift = 0
        for change in changes {
            if point < change.range.lowerBound { break }
            if point < change.range.upperBound {
                return change.range.lowerBound + shift + change.length
            }
            shift += change.delta
        }
        return point + shift
    }
}

private func fenceLength(_ line: ArraySlice<Unicode.Scalar>) -> Int {
    line.prefix(while: { $0 == "`" }).count
}

private func closesMarkdownFence(_ line: ArraySlice<Unicode.Scalar>, lengths: ClosedRange<Int>) -> Bool {
    let trimmed = line.drop(while: isKotlinWhitespace)
    let length = fenceLength(trimmed)
    return lengths.contains(length) && trimmed.dropFirst(length).allSatisfy(isKotlinWhitespace)
}

/// Kotlin `CharSequence.trim()`: `Character.isWhitespace || isSpaceChar`.
private func isKotlinWhitespace(_ scalar: Unicode.Scalar) -> Bool {
    (0x09...0x0D).contains(scalar.value) || (0x1C...0x1F).contains(scalar.value) || isSeparator(scalar)
}

public struct ComposerDraftChange: Hashable, Sendable {
    public let range: ComposerScalarRange
    public let text: String

    init(_ range: ComposerScalarRange, _ text: String) {
        self.range = range
        self.text = text
    }

    var length: Int { text.unicodeScalars.count }
    var delta: Int { length - range.count }
}
