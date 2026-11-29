extension HomeActivityCard {
    public enum EndAction {
        case decline(sid: String)
        case end(sid: String, title: String)

        public var sid: String {
            switch self {
            case .decline(let sid), .end(let sid, _): sid
            }
        }

        public var title: String {
            switch self {
            case .decline: "Decline"
            case .end(_, let title): title
            }
        }

        @MainActor
        public func perform(using calls: CallStore) async {
            switch self {
            case .decline(let sid): await calls.decline(sid: sid)
            case .end(let sid, _): await calls.end(sid: sid)
            }
        }
    }
}
