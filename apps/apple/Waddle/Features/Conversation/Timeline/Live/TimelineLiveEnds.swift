import SwiftUI
import WaddleKit

struct TimelineLiveMarker: View {
    let model: TimelineWindowModel
    let id: String
    let enabled: Bool

    @State private var leavingLiveEdge = SettlingReport()

    private struct Sample: Equatable, Sendable {
        let generation: Int
        let onScreen: Bool
        let near: Bool
    }

    var body: some View {
        let _ = model.scrollUpdate
        let generation = model.completedScrollGeneration
        Color.clear
            .frame(height: 1)
            .id(id)
            .onGeometryChange(for: Sample.self) { geometry in
                let frame = CGRect(origin: .zero, size: geometry.size)
                guard let viewport = geometry.bounds(of: .scrollView), !viewport.isEmpty else {
                    return Sample(generation: generation, onScreen: false, near: false)
                }
                return Sample(
                    generation: generation, onScreen: viewport.intersects(frame),
                    near: viewport.insetBy(dx: 0, dy: -48).intersects(frame)
                )
            } action: { sample in
                guard enabled, model.mode == .live, !model.isScrollPending,
                      sample.generation == model.completedScrollGeneration else { return }
                model.liveMarker(onScreen: sample.onScreen, near: sample.near, generation: sample.generation)
                if sample.near {
                    leavingLiveEdge.cancel()
                } else {
                    leavingLiveEdge.settle { model.showLeftLiveEdge() }
                }
            }
            .onDisappear { leavingLiveEdge.cancel() }
            .accessibilityHidden(true)
    }
}

struct TimelineLiveOlderEnd: View {
    @Environment(SessionCoordinator.self) private var session

    let model: TimelineWindowModel
    let timeline: ConversationTimeline
    let header: ConversationHeaderText
    let range: Range<Int>
    let revision: UInt64

    private struct HeaderSample: Equatable, Sendable {
        let generation: Int
        let visible: Bool
        let actionable: Bool
    }

    var body: some View {
        let _ = model.scrollUpdate
        let generation = model.completedScrollGeneration
        if range.lowerBound > 0 {
            TimelineWindowEdge(generation: generation, fillHoldsEdge: model.fillHoldsEdge) { sample, explicit in
                guard sample.visible else { return }
                report(generation: sample.generation, controlVisible: true, historyActionable: false, explicit: explicit)
            }
        } else {
            let state = session.history.state(of: timeline.conversation)
            let actionable = !state.isLoading && (state.failed || (state.hasLoadedLatest && state.hasMoreOlder))
            TimelineHistoryHeader(state: state, header: header, loadsOnAppear: false) {
                report(generation: generation, controlVisible: false, historyActionable: actionable, explicit: true)
            }
            .onGeometryChange(for: HeaderSample.self) { geometry in
                let visible = geometry.bounds(of: .scrollView).map {
                    $0.height > 0 && $0.minY <= 0 && $0.maxY >= geometry.size.height
                } ?? false
                return HeaderSample(generation: generation, visible: visible, actionable: actionable)
            } action: { sample in
                guard sample.visible else { return }
                report(
                    generation: sample.generation, controlVisible: false,
                    historyActionable: sample.actionable, explicit: false
                )
            }
        }
    }

    private func report(generation: Int, controlVisible: Bool, historyActionable: Bool, explicit: Bool) {
        guard !range.isEmpty, model.mode == .live, timeline.revision == revision else { return }
        model.reachedLiveOlderEnd(
            range: range, revision: revision, generation: generation,
            controlVisible: controlVisible, historyActionable: historyActionable, explicit: explicit
        )
    }
}

