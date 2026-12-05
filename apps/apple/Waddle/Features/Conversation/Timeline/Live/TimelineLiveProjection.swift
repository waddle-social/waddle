import WaddleKit

/// A chronological suffix of the window, with boundaries independent of its indices.
struct TimelineLiveProjection {
    private(set) var range = 0..<0
    private(set) var partition = TimelineChunks()

    mutating func reset(in window: Range<Int>, index: TimelineFeedIndex, count: Int) {
        range = max(window.lowerBound, window.upperBound - count)..<window.upperBound
        partition = TimelineChunks()
        updateChunks(in: index)
    }

    mutating func resolve(in window: Range<Int>, index: TimelineFeedIndex, firstPaintCount: Int) {
        var first = window.upperBound
        for chunk in partition.chunks {
            for id in chunk.rowIDs {
                if let position = index.position(of: id), window.contains(position) {
                    first = min(first, position)
                }
            }
        }
        guard first < window.upperBound else {
            reset(in: window, index: index, count: firstPaintCount)
            return
        }
        range = first..<window.upperBound
        updateChunks(in: index)
    }

    mutating func fill(in window: Range<Int>, index: TimelineFeedIndex) {
        range = max(window.lowerBound, range.lowerBound - TimelineChunks.size)..<window.upperBound
        updateChunks(in: index)
    }

    private mutating func updateChunks(in index: TimelineFeedIndex) {
        partition.update(Array(index.ids[range]))
    }
}
