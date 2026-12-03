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
    let slideAnchor: ThreadViewport.Row?

    let isRestoring: Bool

    var entryCount: Int { rowIDs.count }
}

extension EnvironmentValues {
    var timelineDidRender: ((ConversationID, TimelineRenderState, ThreadViewportMeasurements) -> Void)? {
        get { self[TimelineRenderObserverKey.self] }
        set { self[TimelineRenderObserverKey.self] = newValue }
    }
}

private enum TimelineRenderObserverKey: EnvironmentKey {
    static let defaultValue: ((ConversationID, TimelineRenderState, ThreadViewportMeasurements) -> Void)? = nil
}
