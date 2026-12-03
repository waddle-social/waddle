import SwiftUI
import WaddleKit

/// The projection a hosted check saw laid out, independent of lazy row creation.
struct TimelineRenderState: Equatable {
    let range: Range<Int>
    let rowIDs: [String]
    let revision: UInt64
    let isFollowingLatest: Bool
    let reachesOldest: Bool
    let isAtLiveEdge: Bool
    let unseenCount: Int
    let showsJump: Bool
    let slideAnchor: ThreadViewport.Row?

    let isRestoring: Bool

    var entryCount: Int { rowIDs.count }
}

typealias TimelineRenderObserver = (
    ConversationID, TimelineRenderState, ThreadViewportMeasurements, @escaping () -> Void
) -> Void

extension EnvironmentValues {
    var timelineDidRender: TimelineRenderObserver? {
        get { self[TimelineRenderObserverKey.self] }
        set { self[TimelineRenderObserverKey.self] = newValue }
    }
}

private enum TimelineRenderObserverKey: EnvironmentKey {
    static let defaultValue: TimelineRenderObserver? = nil
}
