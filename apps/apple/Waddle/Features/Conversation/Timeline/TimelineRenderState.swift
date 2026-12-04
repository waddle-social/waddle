import SwiftUI
import WaddleKit

/// The projection a hosted check saw laid out, independent of lazy row creation.
struct TimelineRenderState: Equatable {
    let range: Range<Int>
    let rowIDs: [String]
    let revision: UInt64
    let reachesOldest: Bool
    let isAtLiveEdge: Bool
    let unseenCount: Int
    let showsJump: Bool
    let isScrollPending: Bool

    var entryCount: Int { rowIDs.count }
}

typealias TimelineRenderObserver = (
    ConversationID, TimelineRenderState, @escaping () -> Void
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

/// Where the rows on screen sit, for hosted checks only. The app installs no probe, so its
/// rows are not measured.
@MainActor
final class TimelineRowProbe {
    struct Frame: Equatable {
        let id: String
        /// From the top of the readable viewport.
        let top: CGFloat
        let height: CGFloat
    }

    private var visible: [String: Frame] = [:]
    var frames: [Frame] { visible.values.sorted { $0.top == $1.top ? $0.id < $1.id : $0.top < $1.top } }

    fileprivate func record(_ frame: Frame?, id: String) {
        visible[id] = frame
    }
}

extension EnvironmentValues {
    var timelineRowProbe: TimelineRowProbe? {
        get { self[TimelineRowProbeKey.self] }
        set { self[TimelineRowProbeKey.self] = newValue }
    }
}

private enum TimelineRowProbeKey: EnvironmentKey {
    static let defaultValue: TimelineRowProbe? = nil
}

struct TimelineRowProbing: ViewModifier {
    @Environment(\.timelineRowProbe) private var probe
    let id: String

    func body(content: Content) -> some View {
        if let probe {
            content
                .onGeometryChange(for: TimelineRowProbe.Frame?.self) { geometry in
                    guard let viewport = geometry.bounds(of: .scrollView),
                          viewport.intersects(CGRect(origin: .zero, size: geometry.size)) else { return nil }
                    return TimelineRowProbe.Frame(id: id, top: -viewport.minY, height: geometry.size.height)
                } action: { probe.record($0, id: id) }
                .onDisappear { probe.record(nil, id: id) }
        } else {
            content
        }
    }
}
