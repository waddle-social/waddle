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

    static let liveEdgeID = "thread-live-edge"

    init(newestFirst: Bool, request: ThreadViewportRequest?, liveEdgeID: String = ThreadScrollAnchor.liveEdgeID) {
        self.newestFirst = newestFirst
        self.request = request
        self.liveEdgeID = liveEdgeID
    }

    func body(content: Content) -> some View {
        if #available(iOS 18.0, macOS 15.0, *) {
            content.modifier(ThreadEdgeScroll(newestFirst: newestFirst, request: request))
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
    @State private var position = ScrollPosition(idType: String.self)

    init(newestFirst: Bool, request: ThreadViewportRequest?) {
        self.newestFirst = newestFirst
        self.request = request
    }

    func body(content: Content) -> some View {
        let anchor: UnitPoint = newestFirst ? .top : .bottom
        content
            .defaultScrollAnchor(anchor, for: .initialOffset)
            .defaultScrollAnchor(anchor, for: .alignment)
            .scrollPosition($position, anchor: .top)
            .onChange(of: request) {
                guard let request else { return }
                withAnimation(request.animated ? .easeOut(duration: 0.25) : nil) {
                    position.scrollTo(edge: newestFirst ? .top : .bottom)
                }
            }
    }
}
