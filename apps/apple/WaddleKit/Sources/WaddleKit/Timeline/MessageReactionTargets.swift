/// Eligible rows for quick reaction shortcuts in timeline navigation order.
public struct MessageReactionTargets: Equatable, Sendable {
    public let ids: [String]
    public let newestID: String?

    public init(
        items: [TimelineItem],
        threadRootID: String? = nil,
        editingID: String? = nil,
        deliveryState: (String) -> DeliveryState? = { _ in nil }
    ) {
        var eligible = items.filter {
            Self.isEligible($0, editingID: editingID, deliveryState: deliveryState)
        }
        // The root comes before its replies in either scroll order.
        if let threadRootID, let index = eligible.firstIndex(where: { $0.targetableIDs.contains(threadRootID) }) {
            let root = eligible.remove(at: index)
            eligible.insert(root, at: 0)
        }
        let newestTime = eligible.lazy.map(\.sentAt).max()
        ids = eligible.map(\.presentationID)
        newestID = eligible.last { $0.sentAt == newestTime }?.presentationID
    }

    public static func isEligible(
        _ item: TimelineItem, editingID: String?, deliveryState: (String) -> DeliveryState?
    ) -> Bool {
        guard item.callAnchor == nil, MessageActions.canReact(to: item), editingID != item.presentationID else {
            return false
        }
        guard item.isMine else { return true }
        switch deliveryState(item.id) {
        case .sending, .queued, .failed: return false
        case .sent, .acknowledged: return true
        case nil: return !item.isLocalEcho
        }
    }
}
