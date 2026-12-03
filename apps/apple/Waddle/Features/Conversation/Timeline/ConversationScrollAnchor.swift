import SwiftUI

/// Which end the conversation's scroll view holds on to. The chat order keeps its
/// bottom, where the newest message is: binding a scroll position there would track
/// the top row instead and let the bottom drift as rows above are measured. The
/// social order keeps its top row, so rows inserted above the reader leave it in place.
struct ConversationScrollAnchor: ViewModifier {
    let newestFirst: Bool
    @State private var topRowID: String?

    init(newestFirst: Bool) {
        self.newestFirst = newestFirst
    }

    func body(content: Content) -> some View {
        if newestFirst {
            content
                .defaultScrollAnchor(.top)
                .scrollPosition(id: $topRowID, anchor: .top)
        } else {
            content.defaultScrollAnchor(.bottom)
        }
    }
}
