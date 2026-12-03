import SwiftUI

struct ThreadViewportRequest: Equatable {
    private let id = UUID()
    let animated: Bool

    init(animated: Bool) {
        self.animated = animated
    }
}

struct ThreadScrollAnchor: ViewModifier {
    let newestFirst: Bool
    let request: ThreadViewportRequest?
    let liveEdgeID: String
    /// Stay at the latest end when the content's size changes there. The conversation
    /// does; a thread places itself after each change.
    let followsSizeChanges: Bool

    static let liveEdgeID = "thread-live-edge"

    init(
        newestFirst: Bool, request: ThreadViewportRequest?, liveEdgeID: String = ThreadScrollAnchor.liveEdgeID,
        followsSizeChanges: Bool = false
    ) {
        self.newestFirst = newestFirst
        self.request = request
        self.liveEdgeID = liveEdgeID
        self.followsSizeChanges = followsSizeChanges
    }

    func body(content: Content) -> some View {
        if #available(iOS 18.0, macOS 15.0, *) {
            content.modifier(ThreadEdgeScroll(newestFirst: newestFirst, request: request, followsSizeChanges: followsSizeChanges))
        } else {
            content.modifier(LegacyThreadEdgeScroll(newestFirst: newestFirst, request: request, liveEdgeID: liveEdgeID))
        }
    }
}

struct LegacyThreadEdgeScroll: ViewModifier {
    let newestFirst: Bool
    let request: ThreadViewportRequest?
    let liveEdgeID: String
    @State private var topRowID: String?

    init(newestFirst: Bool, request: ThreadViewportRequest?, liveEdgeID: String) {
        self.newestFirst = newestFirst
        self.request = request
        self.liveEdgeID = liveEdgeID
    }

    func body(content: Content) -> some View {
        content
            .defaultScrollAnchor(newestFirst ? .top : .bottom)
            .scrollPosition(id: $topRowID, anchor: .top)
            .onChange(of: request) {
                guard let request else { return }
                withAnimation(request.animated ? .easeOut(duration: 0.25) : nil) {
                    topRowID = liveEdgeID
                }
            }
    }
}

@available(iOS 18.0, macOS 15.0, *)
private struct ThreadEdgeScroll: ViewModifier {
    let newestFirst: Bool
    let request: ThreadViewportRequest?
    let followsSizeChanges: Bool
    @State private var position = ScrollPosition(idType: String.self)

    init(newestFirst: Bool, request: ThreadViewportRequest?, followsSizeChanges: Bool) {
        self.newestFirst = newestFirst
        self.request = request
        self.followsSizeChanges = followsSizeChanges
    }

    func body(content: Content) -> some View {
        let anchor: UnitPoint = newestFirst ? .top : .bottom
        content
            .defaultScrollAnchor(anchor, for: .initialOffset)
            .defaultScrollAnchor(anchor, for: .alignment)
            .defaultScrollAnchor(followsSizeChanges ? anchor : nil, for: .sizeChanges)
            .scrollPosition($position, anchor: .top)
            .onChange(of: request) {
                guard let request else { return }
                withAnimation(request.animated ? .easeOut(duration: 0.25) : nil) {
                    position.scrollTo(edge: newestFirst ? .top : .bottom)
                }
            }
    }
}
