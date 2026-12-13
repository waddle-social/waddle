import SwiftUI
import WaddleKit

/// The scrolling feed. In the chat order the newest message is at the
/// bottom and older pages load at the top; in the social order the newest
/// is at the top and older pages load at the bottom. Either way, new
/// messages keep the view pinned to the live edge only when it already
/// sits there.
struct ConversationTimelineList: View {
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.timelineKeepsNewestRowsLive) private var keepsNewestRowsLive

    let conversation: ConversationID
    let header: ConversationHeaderText
    let unreadAnchorID: String?
    let newestFirst: Bool

    var body: some View {
        // A new list per order, so its scroll state starts over.
        TimelineScroller(
            conversation: conversation,
            header: header,
            unreadAnchorID: unreadAnchorID,
            newestFirst: newestFirst,
            keepsNewestRowsLive: keepsNewestRowsLive
        )
        .id(newestFirst)
        #if os(macOS)
        .onDisappear { actions.keyboard.update(rows: [], newestFirst: newestFirst) }
        #endif
    }
}
