import Foundation

/// Cuts scalar text into runs whose style set is constant. A labelled
/// mention shows its label once, in place of the text it covers.
enum RichTextSegmenter {
    /// Visits source chunks in order, retaining spans that reach the next chunk.
    struct StyleCursor {
        private let ordered: [(offset: Int, element: RichStyledRange)]
        private var active: [(offset: Int, element: RichStyledRange)] = []
        private var next = 0

        init(_ styles: [RichStyledRange]) {
            ordered = styles.enumerated().sorted { $0.element.range.lowerBound < $1.element.range.lowerBound }
        }

        mutating func intersecting(_ range: Range<Int>) -> [RichStyledRange] {
            active.removeAll { $0.element.range.upperBound <= range.lowerBound }
            while next < ordered.count, ordered[next].element.range.lowerBound < range.upperBound {
                let entry = ordered[next]
                if entry.element.range.upperBound > range.lowerBound { active.append(entry) }
                next += 1
            }
            // Overlapping labelled mentions keep their original precedence.
            return active.sorted { $0.offset < $1.offset }.map(\.element)
        }
    }

    /// Project retained source ranges into one item, so a style that spans
    /// a removed list prefix still has one continuous range.
    static func join(
        _ source: [Unicode.Scalar], ranges: [Range<Int>], styles: [RichStyledRange]
    ) -> (scalars: [Unicode.Scalar], styles: [RichStyledRange]) {
        let start = ranges[0].lowerBound
        let end = ranges[ranges.count - 1].upperBound
        func remap(_ offset: (Int) -> Int) -> [RichStyledRange] {
            styles.compactMap { styled in
                let lower = offset(min(max(styled.range.lowerBound, start), end))
                let upper = offset(min(max(styled.range.upperBound, start), end))
                return lower < upper ? RichStyledRange(style: styled.style, range: lower..<upper) : nil
            }
        }
        if ranges.count == 1 {
            return (Array(source[start..<end]), remap { $0 - start })
        }

        var scalars: [Unicode.Scalar] = []
        var offsets: [Int] = []
        offsets.reserveCapacity(end - start + 1)
        for range in ranges {
            while start + offsets.count < range.lowerBound { offsets.append(scalars.count) }
            for scalar in source[range] {
                offsets.append(scalars.count)
                scalars.append(scalar)
            }
        }
        offsets.append(scalars.count)
        return (scalars, remap { offsets[$0 - start] })
    }

    static func segments(_ scalars: [Unicode.Scalar], styles: [RichStyledRange]) -> [RichSegment] {
        guard !scalars.isEmpty else { return [] }
        let count = scalars.count
        let clampedStyles = styles.compactMap { styled -> RichStyledRange? in
            let lower = max(0, styled.range.lowerBound)
            let upper = min(count, styled.range.upperBound)
            return lower < upper ? RichStyledRange(style: styled.style, range: lower..<upper) : nil
        }
        var cuts = Set([0, count])
        for styled in clampedStyles {
            cuts.insert(styled.range.lowerBound)
            cuts.insert(styled.range.upperBound)
        }
        let bounds = cuts.sorted()
        var segments: [RichSegment] = []
        for (lower, upper) in zip(bounds, bounds.dropFirst()) {
            let covering = clampedStyles.filter { $0.range.lowerBound <= lower && $0.range.upperBound >= upper }
            let active = Set(covering.map(\.style))
            let text: String
            if let labelled = covering.first(where: { $0.style.mentionLabel != nil }),
               let label = labelled.style.mentionLabel {
                guard lower == labelled.range.lowerBound else { continue }
                text = label
            } else {
                text = string(scalars[lower..<upper])
            }
            if let last = segments.last, last.styles == active {
                segments[segments.count - 1] = RichSegment(text: last.text + text, styles: active)
            } else {
                segments.append(RichSegment(text: text, styles: active))
            }
        }
        return segments
    }

    static func string(_ scalars: ArraySlice<Unicode.Scalar>) -> String {
        var view = String.UnicodeScalarView()
        view.append(contentsOf: scalars)
        return String(view)
    }
}
