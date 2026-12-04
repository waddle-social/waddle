/// A suffix of the chronological feed. Resolve it after each publication
/// so the range addresses the same index the list will render.
public struct TimelineWindow: Equatable, Sendable {
    public struct Sizes: Equatable, Sendable {
        public static let standard = Sizes()

        public let size: Int
        public let step: Int
        public let growStep: Int

        public init(size: Int = 150, step: Int = 50, growStep: Int = 150) {
            precondition(size > 0 && step > 0 && growStep > 0 && size <= Int.max - step)
            self.size = size
            self.step = step
            self.growStep = growStep
        }
    }

    private let sizes: Sizes
    private var rowIDs: ArraySlice<String> = []
    public private(set) var range: Range<Int> = 0..<0

    public init(sizes: Sizes = .standard) {
        self.sizes = sizes
    }

    public var reachesOldest: Bool { range.lowerBound == 0 }
    public var isEmpty: Bool { range.isEmpty }

    @discardableResult
    public mutating func resolve(in index: TimelineFeedIndex, trimming: Bool = false) -> Range<Int> {
        guard let firstSurvivor = rowIDs.lazy.compactMap({ index.position(of: $0) }).min() else {
            trimToLatest(in: index)
            return range
        }

        var start = reachesOldest ? 0 : firstSurvivor
        if trimming, index.count - start > sizes.size + sizes.step,
           let previousNewest = rowIDs.last.flatMap({ index.position(of: $0) }) {
            // Keep the last page the reader already had, plus the whole incoming batch.
            start = max(0, previousNewest + 1 - sizes.size)
        }
        setStart(start, in: index)
        return range
    }

    @discardableResult
    public mutating func grow(in index: TimelineFeedIndex) -> Bool {
        let start = max(0, range.lowerBound - sizes.growStep)
        guard start < range.lowerBound else { return false }
        setStart(start, in: index)
        return true
    }

    @discardableResult
    public mutating func include(_ id: String, in index: TimelineFeedIndex) -> Bool {
        guard let position = index.position(of: id) else { return false }
        setStart(min(range.lowerBound, max(0, position - sizes.size / 2)), in: index)
        return true
    }

    public mutating func trimToLatest(in index: TimelineFeedIndex) {
        setStart(max(0, index.count - sizes.size), in: index)
    }

    private mutating func setStart(_ start: Int, in index: TimelineFeedIndex) {
        range = start..<index.count
        rowIDs = index.ids[range]
    }
}
