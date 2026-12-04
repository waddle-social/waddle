/// A reader's contiguous slice of the chronological feed. Resolve it after
/// every publication so the range always addresses the current feed index.
public struct TimelineWindow: Equatable, Sendable {
    public struct Sizes: Equatable, Sendable {
        public static let standard = Sizes()

        /// Rows the window holds after a slide or a jump.
        public let size: Int
        /// Rows a slide moves by, and how far the window may grow past
        /// `size` at the latest end before it drops that many old rows.
        public let step: Int
        /// A row this close to an end of the window, with more rows loaded
        /// beyond that end, calls for a slide.
        public let threshold: Int

        public init(size: Int = 150, step: Int = 50, threshold: Int = 20) {
            precondition(size > 0 && step > 0 && threshold >= 0 && size <= Int.max - step)
            self.size = size
            self.step = step
            self.threshold = threshold
        }
    }

    public enum Direction: Equatable, Sendable {
        case older
        case newer
    }

    private enum Mode: Equatable, Sendable {
        case following
        case held
        case detached
    }

    private let sizes: Sizes
    private var mode: Mode = .following
    private var feedCount = 0
    /// Interior IDs preserve the span when an end disappears or a timestamp changes the order.
    private var rowIDs: [String] = []
    public private(set) var range: Range<Int> = 0..<0

    public init(sizes: Sizes = .standard) {
        self.sizes = sizes
    }

    public var isFollowingLatest: Bool { mode == .following }
    public var isHeld: Bool { mode == .held }
    public var reachesLatest: Bool { range.upperBound == feedCount }
    public var reachesOldest: Bool { range.lowerBound == 0 }
    public var isEmpty: Bool { range.isEmpty }

    @discardableResult
    public mutating func resolve(in index: TimelineFeedIndex, protecting: Set<String> = []) -> Range<Int> {
        guard index.count > sizes.size, let anchored = anchoredRange(in: index) else {
            jumpToLatest(in: index)
            return range
        }
        if mode != .following {
            recordAnchoredRange(anchored, in: index)
            return range
        }

        let minimumStart = index.count - sizes.size
        let start = min(anchored.lowerBound, minimumStart)
        let extra = minimumStart - start
        // A publication may add several steps' worth of rows at once.
        let drop = extra > sizes.step ? (extra - 1) / sizes.step * sizes.step : 0
        let nextStart = start + drop
        let blocked = drop > 0 && rowIDs.contains { id in
            protecting.contains(id) && index.position(of: id).map { $0 < nextStart } == true
        }
        if blocked {
            mode = .held
            recordAnchoredRange(anchored, in: index)
        } else {
            setRange(nextStart..<index.count, in: index, mode: .following)
        }
        return range
    }

    @discardableResult
    public mutating func slide(_ direction: Direction, in index: TimelineFeedIndex) -> Bool {
        let current = anchoredRange(in: index) ?? latestRange(in: index)
        let next: Range<Int>
        switch direction {
        case .older:
            guard current.lowerBound > 0 else { return false }
            let start = current.lowerBound - min(sizes.step, current.lowerBound)
            next = start..<min(current.upperBound, start + sizes.size)
        case .newer:
            guard current.upperBound < index.count else { return false }
            let end = current.upperBound + min(sizes.step, index.count - current.upperBound)
            next = max(current.lowerBound, end - sizes.size)..<end
        }
        let follows = direction == .newer && next.upperBound == index.count
        setRange(next, in: index, mode: follows ? .following : .detached)
        return true
    }

    @discardableResult
    public mutating func center(on id: String, in index: TimelineFeedIndex) -> Bool {
        guard let position = index.position(of: id) else { return false }
        let count = min(sizes.size, index.count)
        let start = min(max(0, position - count / 2), index.count - count)
        let end = start + count
        setRange(start..<end, in: index, mode: end == index.count ? .following : .detached)
        return true
    }

    public mutating func jumpToLatest(in index: TimelineFeedIndex) {
        setRange(latestRange(in: index), in: index, mode: .following)
    }

    public func slideDirection(toKeep id: String, in index: TimelineFeedIndex) -> Direction? {
        guard let current = anchoredRange(in: index), let position = index.position(of: id),
              current.contains(position) else { return nil }
        let olderDistance = position - current.lowerBound
        let newerDistance = current.upperBound - 1 - position
        let canSlideOlder = current.lowerBound > 0 && olderDistance < sizes.threshold
        let canSlideNewer = current.upperBound < index.count && newerDistance < sizes.threshold
        if canSlideOlder && (!canSlideNewer || olderDistance <= newerDistance) { return .older }
        return canSlideNewer ? .newer : nil
    }

    @discardableResult
    public mutating func keep(_ id: String, in index: TimelineFeedIndex) -> Bool {
        guard let direction = slideDirection(toKeep: id, in: index) else { return false }
        return slide(direction, in: index)
    }

    private func latestRange(in index: TimelineFeedIndex) -> Range<Int> {
        max(0, index.count - sizes.size)..<index.count
    }

    private func anchoredRange(in index: TimelineFeedIndex) -> Range<Int>? {
        var start = index.count
        var end = 0
        for id in rowIDs {
            guard let position = index.position(of: id) else { continue }
            start = min(start, position)
            end = max(end, position + 1)
        }
        return start < end ? start..<end : nil
    }

    private mutating func recordAnchoredRange(_ anchored: Range<Int>, in index: TimelineFeedIndex) {
        // An insertion between the anchors must fit inside the same bound.
        let cap = sizes.size + sizes.step
        let end = anchored.lowerBound + min(anchored.count, cap)
        setRange(anchored.lowerBound..<end, in: index, mode: mode)
    }

    private mutating func setRange(_ range: Range<Int>, in index: TimelineFeedIndex, mode: Mode) {
        self.range = range
        self.mode = mode
        feedCount = index.count
        rowIDs = Array(index.ids[range])
    }
}
