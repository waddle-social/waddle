import SwiftUI
import WaddleKit

struct TimelineLiveMarker: View {
    @Environment(MessageActionModel.self) private var actions

    let model: TimelineWindowModel
    let id: String
    let enabled: Bool

    @State private var leavingLiveEdge = SettlingReport()

    private struct Sample: Equatable, Sendable {
        let generation: Int
        let onScreen: Bool
        let near: Bool
        let focused: String?
    }

    var body: some View {
        let _ = model.scrollUpdate
        let generation = model.completedScrollGeneration
        let focused = actions.keyboardFocusedMessageID
        Color.clear
            .frame(height: 1)
            .id(id)
            // Read the generation in the geometry view's body, not only in an
            // onGeometryChange transform: a stationary marker still needs a new sample.
            .background {
                GeometryReader { geometry in
                    let frame = CGRect(origin: .zero, size: geometry.size)
                    let sample = geometry.bounds(of: .scrollView).flatMap { viewport -> Sample? in
                        guard !viewport.isEmpty else { return nil }
                        return Sample(
                            // "Pinned" allows two points: with the Xcode 26.1 SDK a scroll to the
                            // marker can rest a point short of it, and the fill then never ran.
                            generation: generation, onScreen: viewport.insetBy(dx: 0, dy: -2).intersects(frame),
                            near: viewport.insetBy(dx: 0, dy: -48).intersects(frame), focused: focused
                        )
                    }
                    Color.clear.onChange(of: sample, initial: true) { _, sample in
                        guard let sample, enabled, model.mode == .live else { return }
                        model.liveMarker(onScreen: sample.onScreen, near: sample.near, generation: sample.generation,
                                         focused: actions.keyboardFocusedMessageID)
                        if sample.near {
                            leavingLiveEdge.cancel()
                        } else {
                            leavingLiveEdge.settle { model.showLeftLiveEdge() }
                        }
                    }
                }
                .allowsHitTesting(false)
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
        let failed: Bool
        let ready: Bool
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
            let ready = model.liveEndsReady
            TimelineHistoryHeader(state: state, header: header, loadsOnAppear: false) {
                report(generation: generation, controlVisible: false, historyActionable: actionable,
                       explicit: true, historyFailed: state.failed)
            }
            .background {
                GeometryReader { geometry in
                    let visible = geometry.bounds(of: .scrollView).map {
                        $0.height > 0 && $0.minY <= 0 && $0.maxY >= geometry.size.height
                    } ?? false
                    // The header may have reported before the marker completed landing.
                    // Readiness must refresh its report even if nothing moved.
                    let sample = HeaderSample(generation: generation, visible: visible, actionable: actionable,
                                              failed: state.failed, ready: ready)
                    Color.clear.onChange(of: sample, initial: true) { _, sample in
                        guard sample.visible, sample.ready else { return }
                        report(generation: sample.generation, controlVisible: false,
                               historyActionable: sample.actionable, explicit: false, historyFailed: sample.failed)
                    }
                }
                .allowsHitTesting(false)
            }
        }
    }

    private func report(
        generation: Int, controlVisible: Bool, historyActionable: Bool, explicit: Bool, historyFailed: Bool = false
    ) {
        guard !range.isEmpty, model.mode == .live, timeline.revision == revision else { return }
        model.reachedLiveOlderEnd(
            range: range, revision: revision, generation: generation,
            controlVisible: controlVisible, historyActionable: historyActionable, explicit: explicit, historyFailed: historyFailed
        )
    }
}

