/// Maps chronological feed positions to presentation IDs and to the rows in the same publication.
public struct TimelineFeedIndex: Equatable, Sendable {
    public let ids: [String]
    let itemIndices: [Int]
    private let positions: [String: Int]

    init(items: [TimelineItem]) {
        var ids: [String] = []
        var itemIndices: [Int] = []
        var positions: [String: Int] = [:]
        for index in items.indices where items[index].isFeedVisible {
            let id = items[index].presentationID
            positions[id] = ids.count
            ids.append(id)
            itemIndices.append(index)
        }
        self.ids = ids
        self.itemIndices = itemIndices
        self.positions = positions
    }

    public var count: Int { ids.count }
    public var isEmpty: Bool { ids.isEmpty }

    public func position(of presentationID: String) -> Int? {
        positions[presentationID]
    }

    public func id(at position: Int) -> String {
        ids[position]
    }
}
