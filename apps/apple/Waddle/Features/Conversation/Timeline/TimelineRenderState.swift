import Foundation
import Observation
import SwiftUI
import WaddleKit

/// The projection a hosted check saw laid out, independent of lazy row creation.
struct TimelineRenderState: Equatable {
    let range: Range<Int>
    let mode: TimelineListMode
    let renderedRange: Range<Int>
    let rowIDs: [String]
    let revision: UInt64
    let reachesOldest: Bool
    let isAtLiveEdge: Bool
    let unseenCount: Int
    let showsJump: Bool
    let isScrollPending: Bool
    /// Live mode only: the live-edge marker is on screen, so the fill may run.
    var isPinnedAtLiveEdge = false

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
        let viewportHeight: CGFloat
    }

    /// Hosted checks can instrument only one row, or give one row independent
    /// layout state without publishing a changed feed entry.
    var onlyRowID: String?
    var growingRowID: String?
    var recordsEntries = false
    private var recordedEntries: [String: (entry: TimelineFeedEntry, owner: UUID)] = [:]
    var entries: [String: TimelineFeedEntry] { recordedEntries.mapValues(\.entry) }
    fileprivate let growth = TimelineProbedRowGrowth()

    func growRow(by height: CGFloat) {
        growth.extraHeight += height
    }

    /// Entry ownership is independent of geometry: off-screen rows report entries too.
    func recordEntry(_ entry: TimelineFeedEntry?, id: String, owner: UUID) {
        guard recordsEntries else { return }
        if let entry {
            recordedEntries[id] = (entry, owner)
        } else if recordedEntries[id]?.owner == owner {
            recordedEntries[id] = nil
        }
    }

    private var visible: [String: (frame: Frame, owner: UUID)] = [:]
    var frames: [Frame] { visible.values.map(\.frame).sorted { $0.top == $1.top ? $0.id < $1.id : $0.top < $1.top } }

    /// `owner` is the row view reporting. When a row is rebuilt under the same id (another
    /// chunk, the other list mode), the old view disappears after the new one has reported,
    /// and must not erase the new one's frame.
    fileprivate func record(_ frame: Frame?, id: String, owner: UUID) {
        if let frame {
            visible[id] = (frame, owner)
        } else if visible[id]?.owner == owner {
            visible[id] = nil
        }
    }
}

@MainActor
@Observable
fileprivate final class TimelineProbedRowGrowth {
    var extraHeight: CGFloat = 0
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
    let entry: TimelineFeedEntry?

    init(id: String, entry: TimelineFeedEntry? = nil) {
        self.id = id
        self.entry = entry
    }

    func body(content: Content) -> some View {
        if let probe, probe.onlyRowID == nil || probe.onlyRowID == id {
            content.modifier(TimelineProbedRow(probe: probe, id: id, entry: entry))
        } else {
            content
        }
    }
}

/// Keep owner state out of the normal row path: only installed probes need it.
private struct TimelineProbedRow: ViewModifier {
    let probe: TimelineRowProbe
    let id: String
    let entry: TimelineFeedEntry?
    @State private var owner = UUID()

    init(probe: TimelineRowProbe, id: String, entry: TimelineFeedEntry?) {
        self.probe = probe
        self.id = id
        self.entry = entry
    }

    func body(content: Content) -> some View {
        testedContent(content)
            .onGeometryChange(for: TimelineRowProbe.Frame?.self) { geometry in
                guard let viewport = geometry.bounds(of: .scrollView),
                      viewport.intersects(CGRect(origin: .zero, size: geometry.size)) else { return nil }
                return TimelineRowProbe.Frame(
                    id: id, top: -viewport.minY, height: geometry.size.height, viewportHeight: viewport.height
                )
            } action: { probe.record($0, id: id, owner: owner) }
            .onDisappear {
                probe.record(nil, id: id, owner: owner)
                probe.recordEntry(nil, id: id, owner: owner)
            }
    }

    @ViewBuilder
    private func testedContent(_ content: Content) -> some View {
        if probe.growingRowID == id {
            content.padding(.bottom, probe.growth.extraHeight)
        } else if probe.recordsEntries {
            content.onChange(of: entry, initial: true) { _, entry in probe.recordEntry(entry, id: id, owner: owner) }
        } else {
            content
        }
    }
}
