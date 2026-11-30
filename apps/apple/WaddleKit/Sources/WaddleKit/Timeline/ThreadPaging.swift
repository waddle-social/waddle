/// Where older replies enter the timeline and when to request them automatically.
public struct ThreadPaging {
    public enum Placement {
        case start
        case beforeRoot
        case end
    }

    private var requestedDuringVisit = false

    public init() {}

    public static func placement(newestFirst: Bool, hasRootRow: Bool) -> Placement {
        if !newestFirst { return .start }
        return hasRootRow ? .beforeRoot : .end
    }

    /// Evaluate when either the control's visibility or paging state changes.
    /// A reader who stays at the control can explicitly request another page.
    public mutating func shouldRequestOlder(visible: Bool, history: ThreadHistoryStore.State) -> Bool {
        if !visible { requestedDuringVisit = false }
        guard visible, !requestedDuringVisit, history == .ready(hasOlder: true) else { return false }
        requestedDuringVisit = true
        return true
    }

    public mutating func requestedManually() {
        requestedDuringVisit = true
    }
}
