import Foundation
import Observation
import WaddleKit

/// Resolves the suffix and queues scrolls that need its rows to render first.
@MainActor
@Observable
final class TimelineWindowModel {
    struct Scroll: Equatable, Sendable {
        enum Destination: Equatable, Sendable {
            case latest
            case follow(animated: Bool)
            case keepPlace(String, atTop: Bool)
            case reveal(String)
            case unread(String)
            case keyboard(String)

            var isLiveEdge: Bool {
                switch self {
                case .latest, .follow: true
                case .keepPlace, .reveal, .unread, .keyboard: false
                }
            }
        }

        let generation: Int
        let destination: Destination
        var cancelsOnDrag = false
    }

    // Synchronization runs during body evaluation, which already has the new inputs.
    @ObservationIgnored private(set) var window: TimelineWindow
    @ObservationIgnored private(set) var unseenCount = 0
    @ObservationIgnored private(set) var scroll: Scroll?
    /// A list opens at its newest row; starting away would flash the jump pill on every open.
    @ObservationIgnored private(set) var isAtLiveEdge = true
    /// What the pill shows. It follows `isAtLiveEdge` once leaving has settled, because the
    /// marker comes and goes within a few layout passes while a list opens.
    @ObservationIgnored private var showsAway = false
    // Exact geometry permits trimming and staged fill, not near-edge following.
    @ObservationIgnored private(set) var isMarkerOnScreen = false
    @ObservationIgnored private(set) var completedScrollGeneration = 0
    @ObservationIgnored private var inFlight: [Scroll] = []
    @ObservationIgnored private var isArrivingAtLatest = false
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var revision: UInt64?
    @ObservationIgnored private var previousIndex: TimelineFeedIndex?
    @ObservationIgnored private var revealRequest: String?
    @ObservationIgnored private var unreadAnchor: String?
    @ObservationIgnored private var deferredKeyboardTarget: String?
    @ObservationIgnored private var hasRevealed = false
    @ObservationIgnored private var historyLoadWaits = false
    @ObservationIgnored private var historyHeaderBlocksReentry = false
    @ObservationIgnored private var historyHeaderVisible: Bool?
    @ObservationIgnored private var deferredHistoryLoadInProgress = false

    @ObservationIgnored private(set) var mode = TimelineListMode.lazy
    @ObservationIgnored private var projection = TimelineLiveProjection()
    @ObservationIgnored private var enabled = false
    @ObservationIgnored private var hasOpened = false
    // Start with three chunks so the newest messages can appear before
    // the rest of the window is laid out. Geometry tunes later entries.
    @ObservationIgnored private var firstPaintCount = 3 * TimelineChunks.size
    @ObservationIgnored private var resolving = false
    @ObservationIgnored private var awaitsLazyMarker = false
    @ObservationIgnored private var liveMarkerGeneration: Int?
    /// The latest geometry of the live-edge marker in live mode, taken whenever it changes,
    /// also during a scroll. A marker that does not move reports nothing, so whatever needs
    /// to know where it is after a scroll reads this instead of waiting for a report.
    @ObservationIgnored private var liveMarkerSample: (onScreen: Bool, near: Bool)?
    /// The sample before the latest one. A fill step that finds the marker just off screen may
    /// follow again only if the marker was on screen right before: the list drifted after the
    /// app's own follow. A reader who scrolled away reports a far sample first.
    @ObservationIgnored private var liveMarkerBefore: (onScreen: Bool, near: Bool)?
    /// Set on entering live mode until the list has come to rest at the live edge. A plain
    /// stack is first laid out from its top, where the older end would look "reached".
    @ObservationIgnored private var landingAttempts: Int?
    /// After the switch to the lazy list, scrolls and scroll requests wait until that stack
    /// exists and has been laid out: a scroll issued in the update that creates it goes nowhere.
    @ObservationIgnored private(set) var awaitsLazyStack = false
    @ObservationIgnored private var hasDeferredTarget = false
    private static let maxLandingAttempts = 5
    /// Short landings and drift share one limit until the fill advances.
    /// Visibility alone is not progress: the marker can drift off again.
    @ObservationIgnored private var fillRetries = 0
    /// The reader's finger is down or the list is coasting from a flick. A scroll the app started
    /// does not count.
    @ObservationIgnored private var isUserScrolling = false
    /// The reader has scrolled since the marker was last seen on screen, so a marker that is now
    /// just off screen is where they left it, not where the layout drifted to.
    @ObservationIgnored private var userScrolledSinceMarkerOnScreen = false
    /// The keyboard-selected row as of the last update. Live mode starts over with the newest
    /// rows only, which would drop an older selection and make the keyboard pick another row.
    @ObservationIgnored private var keyboardSelection: String?
    // Effects and end markers observe this, not the feed's invalidation.
    private(set) var scrollUpdate = 0
    private let sizes: TimelineWindow.Sizes
    private let newestFirst: Bool
    private var invalidation = 0

    init(sizes: TimelineWindow.Sizes = .standard, newestFirst: Bool = false) {
        window = TimelineWindow(sizes: sizes)
        self.sizes = sizes
        self.newestFirst = newestFirst
    }

    var renderedRange: Range<Int> { mode == .live ? projection.range : window.range }
    var chunks: [TimelineChunks.Chunk] { projection.partition.chunks }
    var canFillLive: Bool {
        mode == .live && !isUserScrolling && liveEndsReady && liveMarkerSample?.onScreen == true
            && projection.range.lowerBound > window.range.lowerBound
    }
    var liveEndsReady: Bool { landingAttempts == nil && !isScrollPending }
    /// Before a new geometry sample, the last near-edge report still describes the landing.
    var fillHoldsEdge: Bool { liveMarkerSample?.onScreen == true }
    /// Read by views that must be re-evaluated with the list, whatever SwiftUI makes of their inputs.
    var listUpdate: Int { invalidation }
    var isScrollPending: Bool { scroll != nil || !inFlight.isEmpty }
    var showsJump: Bool { !window.isEmpty && showsAway }

    func synchronize(
        with timeline: ConversationTimeline, protecting focus: String? = nil,
        reveal request: String? = nil, unread anchor: String? = nil, keepsNewestRowsLive: Bool = false
    ) {
        _ = invalidation
        resolving = true
        defer { resolving = false }
        enabled = keepsNewestRowsLive
        let selectionCleared = keyboardSelection != nil && focus == nil
        keyboardSelection = focus
        let index = timeline.feedIndex
        let reveal = request != revealRequest ? request.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        // A reveal is where the reader asked to be; an anchor that turns up later must not move them.
        let unread = request == nil && !hasRevealed && !newestFirst && anchor != unreadAnchor
            ? anchor.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        let seenReveal = revealRequest
        let seenAnchor = unreadAnchor
        revealRequest = request
        unreadAnchor = anchor

        let published = revision != timeline.revision
        let oldWindowCount = window.range.count
        let oldWindowFirst = published && mode == .live && !window.isEmpty
            ? previousIndex?.id(at: window.range.lowerBound) : nil
        let oldestRendered = projection.partition.chunks.first?.rowIDs.first
        if published {
            updatePublication(timeline, protecting: focus, hasIncomingScroll: reveal != nil || unread != nil)
        }
        let target = (reveal ?? unread).flatMap { index.position(of: $0) }
        if !hasOpened {
            hasOpened = !index.isEmpty
            mode = TimelineListMode.initial(eligible: eligible, targetPosition: target)
            if mode == .live {
                projection.reset(in: window.range, index: index, count: firstPaintCount)
                landingAttempts = 0
            } else {
                landingAttempts = nil
                if eligible, target != nil {
                    awaitsLazyMarker = true
                    isAtLiveEdge = false
                }
            }
        } else if mode == .live {
            if published { projection.resolve(in: window.range, index: index, firstPaintCount: firstPaintCount) }
            // Arrivals extend the newest end. Growing the older end is a lazy-list operation.
            let grewOlder = window.range.count > oldWindowCount
                && oldWindowFirst.flatMap { index.position(of: $0) }.map { $0 > window.range.lowerBound } == true
            if TimelineListMode.mustLeave(
                canStayLive: canStayLive, renderedRange: projection.range, targetPosition: target, windowGrew: grewOlder
            ) {
                leaveLive(
                    keeping: target == nil && scroll == nil ? oldestRendered : nil,
                    preservingFollow: target == nil && scroll != nil
                )
            }
        }
        hasDeferredTarget = awaitsLazyStack && (reveal != nil || unread != nil)
        if hasDeferredTarget {
            // Handle the request once the lazy stack is there, exactly as that list always has:
            // widen its window, then scroll.
            revealRequest = seenReveal
            unreadAnchor = seenAnchor
        } else if let reveal, includeTarget(reveal, in: index) {
            hasRevealed = true
            deferredKeyboardTarget = nil
            schedule(.reveal(reveal))
        } else if let unread, includeTarget(unread, in: index) {
            schedule(.unread(unread))
        }
        if published || selectionCleared { reenterIfPossible() }
    }

    private func includeTarget(_ id: String, in index: TimelineFeedIndex) -> Bool {
        if mode == .live, let position = index.position(of: id), projection.range.contains(position) {
            return true
        }
        return window.include(id, in: index)
    }

    private var eligible: Bool {
        TimelineListMode.eligible(
            enabled: enabled, newestFirst: newestFirst, range: window.range,
            indexCount: previousIndex?.count ?? 0, sizes: sizes
        )
    }

    private var canStayLive: Bool {
        TimelineListMode.canStayLive(
            enabled: enabled, newestFirst: newestFirst, range: window.range, indexCount: previousIndex?.count ?? 0
        )
    }

    private func reenterIfPossible() {
        guard mode == .lazy, keyboardSelection == nil, !awaitsLazyStack, !hasDeferredTarget, !historyLoadWaits,
              !deferredHistoryLoadInProgress, !(window.reachesOldest && historyHeaderBlocksReentry),
              let index = previousIndex, !index.isEmpty,
              TimelineListMode.canReenter(eligible: eligible, isAtLiveEdge: isAtLiveEdge,
                                         isScrollPending: isScrollPending) else { return }
        mode = .live
        historyHeaderBlocksReentry = false
        historyHeaderVisible = nil
        landingAttempts = 0
        fillRetries = 0
        awaitsLazyMarker = false
        liveMarkerGeneration = nil
        liveMarkerSample = nil
        projection.reset(in: window.range, index: index, count: firstPaintCount)
        schedule(.follow(animated: false))
        if !resolving { invalidation += 1 }
    }

    private func leaveLive(keeping id: String?, preservingFollow: Bool = false) {
        guard mode == .live else { return }
        mode = .lazy
        landingAttempts = nil
        awaitsLazyStack = true
        awaitsLazyMarker = true
        // A stale edge report from the live stack must not undo the handoff.
        let destination = scroll?.destination ?? inFlight.last?.destination
        if preservingFollow {
            switch destination {
            case .latest, .follow: break
            default: isAtLiveEdge = false
            }
        } else {
            isAtLiveEdge = false
        }
        isMarkerOnScreen = false
        if let id, let position = previousIndex?.position(of: id), window.range.contains(position) {
            schedule(.keepPlace(id, atTop: true))
        }
        if !resolving { invalidation += 1 }
    }

    func reachedLiveOlderEnd(
        range: Range<Int>, revision: UInt64, generation: Int,
        controlVisible: Bool, historyActionable: Bool, explicit: Bool, historyFailed: Bool = false
    ) {
        guard mode == .live, landingAttempts == nil || explicit, !range.isEmpty, range == renderedRange,
              revision == self.revision,
              generation == completedScrollGeneration,
              // Both ends can fit before the first paint has filled the viewport.
              explicit || !controlVisible || !fillHoldsEdge || range == window.range,
              TimelineListMode.mustLeave(
                canStayLive: canStayLive, renderedRange: range, olderControlVisible: controlVisible,
                historyHeaderVisible: !controlVisible, historyActionable: historyActionable,
                explicit: explicit, isScrollPending: isScrollPending
              ) else { return }
        // If both ends fit, the lazy header must still get its deferred load
        // before the marker can bring the list back into live mode.
        if !controlVisible, historyActionable {
            historyHeaderVisible = true
            historyHeaderBlocksReentry = true
            // Merely exposing a retry control must not retry a failed page.
            historyLoadWaits = !historyFailed || explicit
        }
        leaveLive(keeping: projection.partition.chunks.first?.rowIDs.first)
    }

    func liveMarker(onScreen: Bool, near: Bool, generation: Int, focused: String? = nil) {
        guard mode == .live else { return }
        liveMarkerBefore = liveMarkerSample
        liveMarkerSample = (onScreen, near)
        // Acted on now if nothing is moving the list, else when that scroll ends.
        guard !isScrollPending else { return }
        applyLiveMarker(onScreen: onScreen, near: near, generation: completedScrollGeneration, focused: focused)
    }

    private func applyLiveMarker(onScreen: Bool, near: Bool, generation: Int, focused: String?) {
        if onScreen && !isUserScrolling { userScrolledSinceMarkerOnScreen = false }
        let wasLanding = landingAttempts != nil
        if let attempts = landingAttempts {
            if near {
                landingAttempts = nil
            } else if attempts < Self.maxLandingAttempts {
                // The scroll issued with the first render ran before the stack had a layout.
                landingAttempts = attempts + 1
                schedule(.follow(animated: false))
                scrollUpdate += 1
                return
            } else {
                landingAttempts = nil
            }
        }
        let fresh = liveMarkerGeneration != generation
        liveMarkerGeneration = generation
        let markerChanged = isMarkerOnScreen != onScreen
        setAtLiveEdge(near)
        isMarkerOnScreen = onScreen
        // A fill may resume only after geometry has described the completed scroll.
        // Moving within the near-edge band can also pause or resume it.
        if fresh || markerChanged || wasLanding { scrollUpdate += 1 }
        if onScreen, focused == nil, window.range.count > sizes.size + sizes.step,
           let index = previousIndex {
            // Traffic may have stopped while the reader was away. Drop the excess only
            // after exact geometry confirms their return, keeping the newest rows mounted.
            window.trimToLatest(in: index)
            projection.resolve(in: window.range, index: index, firstPaintCount: firstPaintCount)
            schedule(.follow(animated: false))
            invalidation += 1
        }
        requestFillStep()
    }

    func estimateFirstPaint(viewport: Double, height: Double, count: Int) {
        guard viewport > 0, height > 0, count > 0 else { return }
        let estimate = (1.5 * viewport * Double(count) / height).rounded(.up)
        guard estimate.isFinite, estimate > 0 else { return }
        firstPaintCount = Int(min(Double(sizes.size), estimate))
    }

    /// Called on a later main-queue turn, only for the projection the view laid out.
    /// One step of the fill, if it may run at this moment.
    func advanceLiveFill() {
        guard let revision else { return }
        advanceLiveFill(range: projection.range, revision: revision)
    }

    func advanceLiveFill(range: Range<Int>, revision: UInt64) {
        guard !resolving, range == projection.range, revision == self.revision, let index = previousIndex else { return }
        guard canFillLive else {
            followAgainAfterDrift()
            return
        }
        // An idle fill starts a new app-initiated follow, even if the marker
        // has stayed visible since the last drag and never reported again.
        userScrolledSinceMarkerOnScreen = false
        fillRetries = 0
        projection.fill(in: window.range, index: index)
        schedule(.follow(animated: false), cancelsOnDrag: true)
        invalidation += 1
    }

    /// The fill is normally driven by the view, which asks for a step when its body sees the list
    /// at rest with the marker on screen. SwiftUI can skip that onChange when the geometry report
    /// that makes the list fillable arrives in the same update, and nothing would ask again.
    /// Ask from the model too, on a later main-queue turn and only for the projection that is
    /// current now. If the view's own request ran first, the range has changed and this one is
    /// ignored; the view's request takes no range, so it can still run after this one.
    private func requestFillStep() {
        guard canFillLive, let revision else { return }
        let range = projection.range
        Task { @MainActor [weak self] in
            self?.advanceLiveFill(range: range, revision: revision)
        }
    }

    /// Fed from the scroll phase while the reader drags or coasts (iOS 18 and macOS 15 and later;
    /// earlier releases never call it).
    func userScroll(_ active: Bool) {
        guard isUserScrolling != active else { return }
        isUserScrolling = active
        if active {
            userScrolledSinceMarkerOnScreen = true
            // SwiftUI can redeliver a queued follow on the next turn. Invalidate
            // it now so even a delivery after release cannot move the reader.
            if scroll?.cancelsOnDrag == true {
                scroll = nil
                // A sample deferred by the queued scroll will no longer be
                // applied at completion. Restore both edge and visibility.
                if mode == .live, !isScrollPending, let sample = liveMarkerSample {
                    setAtLiveEdge(sample.near)
                    isMarkerOnScreen = sample.onScreen
                }
                scrollUpdate += 1
            }
        } else {
            // The queued step may have run during the drag. Geometry need
            // not change again when the reader lets go.
            requestFillStep()
        }
    }

    /// A fill step is requested while the marker is on screen. If the marker is just off screen
    /// when the step runs, and the sample before it had the marker on screen, the list came to
    /// rest a little short of the end after the follow (a layout settling after rows were added
    /// above). Nothing else would resume the fill, so follow again, as a finished follow does.
    /// A reader who has scrolled away reports a far sample first and is left alone. One who has
    /// scrolled at all since the marker was on screen is left alone too, and the fill pauses
    /// until the marker is back on screen. Without the scroll phase there is no telling a small
    /// nudge from a drift, so such a reader can be followed, at most `maxLandingAttempts` times
    /// per fill step.
    private func followAgainAfterDrift() {
        guard mode == .live, !isUserScrolling, !userScrolledSinceMarkerOnScreen, liveEndsReady,
              projection.range.lowerBound > window.range.lowerBound,
              let sample = liveMarkerSample, sample.near, !sample.onScreen,
              liveMarkerBefore?.onScreen == true, fillRetries < Self.maxLandingAttempts else { return }
        fillRetries += 1
        schedule(.follow(animated: false), cancelsOnDrag: true)
        invalidation += 1
    }

    func setAtLiveEdge(_ atLiveEdge: Bool) {
        if atLiveEdge {
            isArrivingAtLatest = false
        } else {
            isMarkerOnScreen = false
        }
        let changed = isAtLiveEdge != atLiveEdge
        isAtLiveEdge = atLiveEdge
        if changed, enabled, !newestFirst { scrollUpdate += 1 }
        if changed { reenterIfPossible() }
        guard atLiveEdge else { return }
        unseenCount = 0
        if showsAway {
            showsAway = false
            if mode == .live { scrollUpdate += 1 } else { invalidation += 1 }
        }
    }

    /// The marker has stayed away long enough to show it.
    func showLeftLiveEdge() {
        guard !isAtLiveEdge, !showsAway else { return }
        showsAway = true
        if mode == .live { scrollUpdate += 1 } else { invalidation += 1 }
    }

    func lazyStackAppeared() {
        guard awaitsLazyStack else { return }
        // One more turn: the stack has appeared, its rows have not been laid out yet.
        DispatchQueue.main.async { [weak self] in
            guard let self, self.awaitsLazyStack else { return }
            self.awaitsLazyStack = false
            // A marker that arrived during the wait may now qualify, but not
            // while the next synchronization still owes a reveal/unread scroll.
            self.reenterIfPossible()
            if self.mode == .lazy { self.invalidation += 1 }
        }
    }

    /// A newly built lazy marker can appear before the keep-place or reveal lands.
    func lazyMarkerAppeared() {
        guard mode == .lazy, !awaitsLazyMarker else { return }
        setAtLiveEdge(true)
    }

    func setMarkerOnScreen(_ visible: Bool, generation: Int) {
        guard generation == completedScrollGeneration, !hasDeferredTarget else { return }
        if awaitsLazyMarker, mode == .lazy {
            guard visible else { return }
            if isScrollPending {
                // Only a scroll to the newest end can establish the edge before settling.
                let destination = scroll?.destination ?? inFlight.last?.destination
                switch destination {
                case .latest, .follow: break
                default: return
                }
            }
            awaitsLazyMarker = false
        }
        isMarkerOnScreen = visible
        // The lazy stack can report the marker gone while a list opens and not report it back.
        if visible, !isAtLiveEdge { setAtLiveEdge(true) }
    }

    func olderButtonLeftViewport() {
        isArrivingAtLatest = false
    }

    /// `explicit`: the reader activated the button, rather than scrolling it into view.
    func grow(in index: TimelineFeedIndex, explicit: Bool = false) {
        // After a jump the trimmed list can rest at its older end until the scroll arrives.
        guard mode == .lazy, !isScrollPending, !window.reachesOldest, explicit || !isArrivingAtLatest else { return }
        isArrivingAtLatest = false
        let first = index.id(at: window.range.lowerBound)
        guard window.grow(in: index) else { return }
        if !newestFirst { schedule(.keepPlace(first, atTop: true)) }
        invalidation += 1
    }

    func jumpToLatest(in index: TimelineFeedIndex) {
        guard !index.isEmpty else { return }
        queueJump(in: index)
        invalidation += 1
    }

    func focus(_ id: String, in index: TimelineFeedIndex) {
        guard !isJumping,
              let position = index.position(of: id), window.range.contains(position) else { return }
        if isRevealing {
            deferredKeyboardTarget = id
            return
        }
        let latest = scroll?.destination ?? inFlight.last?.destination
        guard latest != .keyboard(id) else { return }
        if mode == .live, TimelineListMode.mustLeave(canStayLive: canStayLive, renderedRange: projection.range, targetPosition: position) {
            leaveLive(keeping: nil)
        }
        schedule(.keyboard(id))
        invalidation += 1
    }

    #if os(macOS)
    func moveFocus(in timeline: ConversationTimeline) -> (id: String, rows: [String])? {
        guard !isJumping, renderedRange.lowerBound > 0,
              let id = MessageFocus.rowID(beyond: renderedRange, in: timeline) else { return nil }
        if mode == .live { leaveLive(keeping: nil) }
        window.include(id, in: timeline.feedIndex)
        focus(id, in: timeline.feedIndex)
        let rows = timeline.feedItems(in: window.range).compactMap { MessageFocus.rowID(for: $0) }
        return (id, newestFirst ? Array(rows.reversed()) : rows)
    }
    #endif

    /// The history header appeared while the list was still being put in place. It loads when
    /// that is over, if it is still laid out then.
    func historyLoadMustWait() -> Bool {
        if historyLoadWaits, !isScrollPending { deferredHistoryLoadInProgress = true }
        historyLoadWaits = isScrollPending
        return historyLoadWaits
    }

    func lazyHistoryHeaderAppeared(_ state: HistoryState) {
        guard enabled, !newestFirst, mode == .lazy, window.reachesOldest, historyHeaderVisible == nil else { return }
        // A short list can report its newest marker before the header's first geometry.
        // Keep the mounted header until a settled sample tells us whether it is visible.
        historyHeaderVisible = true
        historyHeaderBlocksReentry = historyKeepsHeader(state)
    }

    private func historyKeepsHeader(_ state: HistoryState) -> Bool {
        state.isLoading || state.failed || (state.hasLoadedLatest && state.hasMoreOlder)
    }

    func lazyHistoryHeaderVisibility(_ visible: Bool, state: HistoryState, generation: Int) {
        guard enabled, !newestFirst, mode == .lazy, window.reachesOldest,
              generation == completedScrollGeneration else { return }
        // A transient layout during handoff or scrolling must not release the block.
        guard visible || (!isScrollPending && !awaitsLazyStack) else { return }
        historyHeaderVisible = visible
        historyHeaderBlocksReentry = visible && historyKeepsHeader(state)
        reenterIfPossible()
    }

    func historyHeaderDisappeared() {
        historyHeaderVisible = nil
        guard historyLoadWaits || historyHeaderBlocksReentry else { return }
        historyLoadWaits = false
        historyHeaderBlocksReentry = false
        reenterIfPossible()
    }

    func takeWaitingHistoryLoad() -> Bool {
        guard historyLoadWaits, !isScrollPending else { return false }
        historyLoadWaits = false
        // Do not replace the header between releasing its wait and starting the load.
        deferredHistoryLoadInProgress = true
        return true
    }

    func historyLoadFinished(_ state: HistoryState) {
        guard deferredHistoryLoadInProgress else { return }
        deferredHistoryLoadInProgress = false
        historyStateChanged(state)
    }

    func historyStateChanged(_ state: HistoryState) {
        // Empty nonterminal pages do not change the viewport. Keep the visible
        // header in lazy mode through loading, failure and further publications.
        if enabled, !newestFirst, mode == .lazy {
            historyHeaderBlocksReentry = historyHeaderVisible == true && historyKeepsHeader(state)
        }
        guard !state.isLoading, !state.failed else { return }
        reenterIfPossible()
    }

    func beginScrolling(_ rendered: Scroll, focused: String? = nil) -> Bool {
        guard scroll == rendered else { return false }
        scroll = nil
        inFlight.append(rendered)
        switch rendered.destination {
        case .latest, .follow: break
        case .keepPlace(let id, _), .reveal(let id), .unread(let id), .keyboard(let id):
            // A publication during the deferred handoff may have removed the destination.
            guard let position = previousIndex?.position(of: id), renderedRange.contains(position) else {
                endScrolling(rendered, focused: focused)
                return false
            }
        }
        return true
    }

    func endScrolling(_ finished: Scroll, focused: String? = nil) {
        guard let position = inFlight.firstIndex(of: finished) else { return }
        inFlight.remove(at: position)
        // Geometry reported during a scroll may describe a stop along the way.
        isMarkerOnScreen = false
        completedScrollGeneration += 1
        if !isRevealing, let target = deferredKeyboardTarget {
            deferredKeyboardTarget = nil
            if target == focused, !isJumping,
               let position = previousIndex?.position(of: target), window.range.contains(position) {
                if mode == .live, TimelineListMode.mustLeave(
                    canStayLive: canStayLive, renderedRange: projection.range, targetPosition: position
                ) {
                    leaveLive(keeping: nil)
                }
                schedule(.keyboard(target))
            }
        }
        reenterIfPossible()
        // Only a scroll to the live edge leaves the marker where it was last seen. After a scroll
        // to a message the last position may be from before it, and acting on it could trim the
        // target away; the marker reports again for the new generation.
        if !finished.destination.isLiveEdge { liveMarkerSample = nil }
        // With the Xcode 26.1 SDK a follow made right after rows were added above can rest a
        // little short of the end. The fill needs the end itself on screen, so follow again.
        if mode == .live, finished.destination == .follow(animated: false), !isScrollPending, landingAttempts == nil,
           !isUserScrolling, !userScrolledSinceMarkerOnScreen,
           let sample = liveMarkerSample, sample.near, !sample.onScreen, fillRetries < Self.maxLandingAttempts {
            fillRetries += 1
            schedule(.follow(animated: false), cancelsOnDrag: true)
        }
        if mode == .live, !isScrollPending, let sample = liveMarkerSample {
            applyLiveMarker(
                onScreen: sample.onScreen, near: sample.near, generation: completedScrollGeneration, focused: focused
            )
        }
        if mode == .live { scrollUpdate += 1 } else { invalidation += 1 }
        requestFillStep()
    }

    private func hasScroll(where matches: (Scroll.Destination) -> Bool) -> Bool {
        if let scroll, matches(scroll.destination) { return true }
        return inFlight.contains { matches($0.destination) }
    }

    /// Only the newest request decides: a jump that a reveal replaced no longer does.
    private var isJumping: Bool {
        (scroll?.destination ?? inFlight.last?.destination) == .latest
    }

    private var isRevealing: Bool {
        hasScroll { destination in
            if case .reveal = destination { return true }
            return false
        }
    }

    private var canFollow: Bool {
        !hasScroll { destination in
            if case .follow = destination { return false }
            return true
        }
    }

    private func updatePublication(_ timeline: ConversationTimeline, protecting focus: String?, hasIncomingScroll: Bool) {
        let index = timeline.feedIndex
        let previous = previousIndex
        let reachedOldest = window.reachesOldest
        previousIndex = index
        revision = timeline.revision

        let canScroll = !isScrollPending && !hasIncomingScroll
        let previousEnd = previous?.ids.last.flatMap { index.position(of: $0) }
        // A reorder moves existing IDs. Only new IDs beyond the previous newest are arrivals.
        let arrivals = previousEnd.map { end in
            ((end + 1)..<index.count).compactMap { position in
                previous?.position(of: index.id(at: position)) == nil ? timeline.feedItem(at: position) : nil
            }
        } ?? []
        let hasLiveArrival = arrivals.contains { $0.message.isLive && $0.tombstone == nil }
        window.resolve(in: index, trimming: hasLiveArrival && isMarkerOnScreen && focus == nil && canScroll)

        if index.isEmpty { unseenCount = 0 }
        let followsOnly = canFollow
        let wasAway = !isAtLiveEdge
        let firstPublication = previous?.isEmpty ?? true
        let hasNewNewest = firstPublication ? !index.isEmpty : !arrivals.isEmpty
        if enabled, !newestFirst, mode == .lazy, !firstPublication, !wasAway, focus == nil,
           !hasIncomingScroll, !isRevealing,
           arrivals.contains(where: { $0.isMine && $0.tombstone == nil && ($0.message.isLive || $0.isLocalEcho) }) {
            window.trimToLatest(in: index)
            isArrivingAtLatest = true
            unseenCount = 0
            schedule(.follow(animated: false))
            return
        }
        if hasNewNewest, !wasAway, focus == nil, !hasIncomingScroll, followsOnly {
            fillRetries = 0
            unseenCount = 0
            // Not left to the scroll view: with the macOS 26 SDK it does not keep its end when
            // rows are added, and a list can open with its newest rows not yet laid out.
            schedule(.follow(animated: false))
            return
        }
        if wasAway || focus != nil {
            if wasAway, focus == nil, !hasIncomingScroll, !isRevealing,
               arrivals.contains(where: { $0.isMine && $0.tombstone == nil && ($0.message.isLive || $0.isLocalEcho) }) {
                queueJump(in: index)
                return
            }
            unseenCount += arrivals.lazy.filter(\.countsAsUnread).count
        }

        guard !newestFirst, reachedOldest, wasAway, canScroll, let previous,
              let first = previous.ids.first, let firstPosition = index.position(of: first),
              (0..<firstPosition).contains(where: {
                  previous.position(of: index.id(at: $0)) == nil && !timeline.feedItem(at: $0).message.isLive
              }) else { return }
        if let focus, let position = index.position(of: focus), window.range.contains(position) {
            schedule(.keepPlace(focus, atTop: false))
        } else if window.range.contains(firstPosition) {
            schedule(.keepPlace(first, atTop: true))
        }
    }

    private func queueJump(in index: TimelineFeedIndex) {
        window.trimToLatest(in: index)
        if mode == .live { projection.resolve(in: window.range, index: index, firstPaintCount: firstPaintCount) }
        isArrivingAtLatest = true
        deferredKeyboardTarget = nil
        unseenCount = 0
        fillRetries = 0
        schedule(.latest)
    }

    private func schedule(_ destination: Scroll.Destination, cancelsOnDrag: Bool = false) {
        isMarkerOnScreen = false
        switch destination {
        case .latest, .follow: break
        default:
            isArrivingAtLatest = false
            landingAttempts = nil
        }
        generation += 1
        scroll = Scroll(generation: generation, destination: destination, cancelsOnDrag: cancelsOnDrag)
    }
}
