import SwiftUI

/// The conversation's scroll view holds on to the end where the newest message is: the
/// bottom in the chat order, the top in the social order. No scroll position is bound:
/// a bound position tracks one row and pulls the view back to it on later layouts, and
/// the window restores the reader's place itself when rows change around them.
struct ConversationScrollAnchor: ViewModifier {
    let newestFirst: Bool

    init(newestFirst: Bool) {
        self.newestFirst = newestFirst
    }

    func body(content: Content) -> some View {
        content.defaultScrollAnchor(newestFirst ? .top : .bottom)
    }
}
