import Observation
import WaddleKit

/// The window and the scroll work that must wait for its rows to be rendered.
@MainActor
@Observable
final class TimelineWindowModel {
    struct Scroll: Equatable {
        enum Destination: Equatable {
            case latest(animated: Bool)
            case restore([ThreadViewport.Row])
            case reveal(String)
            case unread(String)
            case keyboard(String)
        }

        let generation: Int
        let destination: Destination
    }

    @ObservationIgnored private(set) var window: TimelineWindow
    @ObservationIgnored private(set) var unseenCount = 0
    @ObservationIgnored private(set) var scroll: Scroll?
    @ObservationIgnored private(set) var slideAnchor: ThreadViewport.Row?
    @ObservationIgnored private var edgeVisible = true
    @ObservationIgnored private var olderEdgeVisible = false
    @ObservationIgnored private var newerEdgeVisible = false
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var scrollingGeneration: Int?
    @ObservationIgnored private var revision: UInt64?
    @ObservationIgnored private var previousIndex: TimelineFeedIndex?
    @ObservationIgnored private var renderedIDs: [String] = []
    @ObservationIgnored private var focusedID: String?
    @ObservationIgnored private var revealRequest: String?
    @ObservationIgnored private var unreadAnchor: String?

    private var invalidation = 0

    init(sizes: TimelineWindow.Sizes = .standard) {
        window = TimelineWindow(sizes: sizes)
    }

    var isAtLiveEdge: Bool { window.isFollowingLatest && edgeVisible }
    var showsJump: Bool { !isAtLiveEdge }

    /// Resolve against the same publication the feed cache will read. SwiftUI
    /// already invalidated the body for these inputs, so this does not notify it again.
    func synchronize(
        with timeline: ConversationTimeline, protecting focus: String? = nil,
        visibleRows: [ThreadViewport.Row] = [], restoring savedRows: [ThreadViewport.Row]? = nil,
        reveal request: String? = nil, unread anchor: String? = nil
    ) {
        _ = invalidation
        let index = timeline.feedIndex
        focusedID = focus
        if revision != timeline.revision {
            updatePublication(timeline, visibleRows: visibleRows, restoreRows: savedRows ?? visibleRows, protecting: focus)
        }
        let requestChanged = revealRequest != request
        let anchorChanged = unreadAnchor != anchor
        revealRequest = request
        unreadAnchor = anchor
        if requestChanged, let request, window.center(on: request, in: index) {
            if !window.isFollowingLatest { edgeVisible = false }
            schedule(.reveal(request))
        } else if request == nil, anchorChanged, let anchor, window.center(on: anchor, in: index) {
            if !window.isFollowingLatest { edgeVisible = false }
            schedule(.unread(anchor))
        }
        renderedIDs = Array(index.ids[window.range])
    }

    func setLiveEdgeVisible(_ visible: Bool) {
        guard window.isFollowingLatest, edgeVisible != visible || (visible && unseenCount > 0) else { return }
        edgeVisible = visible
        if visible { unseenCount = 0 }
        invalidation += 1
    }

    func jumpToLatest(in index: TimelineFeedIndex) {
        queueJump(in: index)
        invalidation += 1
    }

    func slide(_ direction: TimelineWindow.Direction, in index: TimelineFeedIndex, visibleRows: [ThreadViewport.Row]) {
        guard canSlide, window.slide(direction, in: index) else { return }
        edgeVisible = false
        restore(visibleRows, in: index)
        invalidation += 1
    }

    func setWindowEdgeVisible(_ visible: Bool, direction: TimelineWindow.Direction) {
        switch direction {
        case .older: olderEdgeVisible = visible
        case .newer: newerEdgeVisible = visible
        }
    }

    func keepVisibleRows(_ rows: [ThreadViewport.Row], in index: TimelineFeedIndex) {
        guard canSlide else { return }
        if window.isHeld {
            // The newer control is at the live end of the held slice.
            if newerEdgeVisible, focusedID == nil { jumpToLatest(in: index) }
            return
        }
        let visibleEdge: TimelineWindow.Direction? = newerEdgeVisible && !window.isFollowingLatest
            ? .newer : (olderEdgeVisible && !window.reachesOldest ? .older : nil)
        let slidAtEdge = visibleEdge.map { window.slide($0, in: index) } == true
        guard slidAtEdge || keep(rows, in: index) else { return }
        edgeVisible = false
        restore(rows, in: index)
        invalidation += 1
    }

    func focus(
        _ id: String, in index: TimelineFeedIndex, visibleRows: [ThreadViewport.Row], replacingRestore: Bool = false
    ) {
        guard let position = index.position(of: id), window.range.contains(position) else { return }
        if replacingRestore {
            if let scroll, case .reveal = scroll.destination { return }
            schedule(.keyboard(id))
            invalidation += 1
            return
        }
        guard canSlide else { return }
        let slid = !window.isHeld && window.keep(id, in: index)
        if slid { edgeVisible = false }
        if visibleRows.contains(where: { $0.id == id }) {
            guard slid else { return }
            restore(visibleRows, in: index)
        } else {
            schedule(.keyboard(id))
        }
        invalidation += 1
    }

    #if os(macOS)
    func moveFocus(
        _ direction: TimelineWindow.Direction, in timeline: ConversationTimeline, newestFirst: Bool
    ) -> (id: String, rows: [String])? {
        guard let id = MessageFocus.rowID(beyond: window.range, direction: direction, in: timeline),
              let position = timeline.feedIndex.position(of: id) else { return nil }
        let index = timeline.feedIndex
        if !window.slide(direction, in: index) || !window.range.contains(position) {
            window.center(on: id, in: index)
        }
        edgeVisible = false
        schedule(.keyboard(id))
        invalidation += 1
        let rows = timeline.feedItems(in: window.range).compactMap { MessageFocus.rowID(for: $0) }
        return (id, newestFirst ? rows.reversed() : rows)
    }
    #endif

    /// Each scroll belongs to one rendered projection, even if the same row
    /// is requested again. A newer scroll can supersede it before layout.
    func take(_ renderedScroll: Scroll?) -> Scroll.Destination? {
        guard let scroll, scroll == renderedScroll else { return nil }
        self.scroll = nil
        return scroll.destination
    }

    func beginScrolling(_ scroll: Scroll) {
        scrollingGeneration = scroll.generation
    }

    func endScrolling(_ scroll: Scroll, then finish: () -> Void) {
        guard scrollingGeneration == scroll.generation else { return }
        scrollingGeneration = nil
        guard generation == scroll.generation else { return }
        finish()
    }

    static func requestAfterHandling(_ target: String, current: String?) -> String? {
        current == target ? nil : current
    }

    private var canSlide: Bool { scroll == nil && scrollingGeneration == nil }

    private var canJumpForOwnSend: Bool {
        guard scrollingGeneration == nil else { return false }
        switch scroll?.destination {
        case nil, .restore: return true
        default: return false
        }
    }

    private func updatePublication(
        _ timeline: ConversationTimeline, visibleRows: [ThreadViewport.Row], restoreRows: [ThreadViewport.Row],
        protecting focus: String?
    ) {
        let index = timeline.feedIndex
        let wasAtEdge = isAtLiveEdge
        let oldWindow = window
        let previous = previousIndex
        revision = timeline.revision
        previousIndex = index
        var protected = Set(focus.map { [$0] } ?? [])
        if !wasAtEdge {
            protected.formUnion(visibleRows.lazy.filter { $0.visibleFraction > 0 }.map(\.id))
        }
        window.resolve(in: index, protecting: protected)
        if !window.isFollowingLatest { edgeVisible = false }

        if index.isEmpty { unseenCount = 0 }
        guard let previous else { return }
        var sentByMe = false
        var arrivals = 0
        if (!wasAtEdge || focus != nil), previous.ids != index.ids {
            // A timestamp can reorder existing rows. An older archive page also adds IDs
            // without a live arrival; still count new archive rows beyond the previous end.
            let previousEnd = previous.ids.last.flatMap { index.position(of: $0) }
            for position in index.ids.indices where previous.position(of: index.id(at: position)) == nil {
                let item = timeline.feedItem(at: position)
                let live = item.message.isLive
                if item.isMine && (live || item.isLocalEcho) { sentByMe = true }
                if item.countsAsUnread, live || previousEnd.map({ position > $0 }) == true {
                    arrivals += 1
                }
            }
        }
        if sentByMe, focus == nil, !wasAtEdge, canJumpForOwnSend {
            queueJump(in: index)
            return
        }
        if wasAtEdge, window.isFollowingLatest, focus == nil, canSlide,
           let newest = index.ids.last, newest != previous.ids.last {
            unseenCount = 0
            // The scroll view keeps its end as the new rows are laid out.
            schedule(.latest(animated: false))
            return
        }
        if !previous.isEmpty, !isAtLiveEdge || focus != nil { unseenCount += arrivals }

        guard canSlide else { return }
        let slid = !window.isHeld && keep(restoreRows, in: index)
        if slid || !index.ids[window.range].elementsEqual(renderedIDs)
            || oldWindow.reachesOldest != window.reachesOldest
            || oldWindow.reachesLatest != window.reachesLatest
            || oldWindow.isFollowingLatest != window.isFollowingLatest {
            restore(restoreRows, in: index)
        }
    }

    private func keep(_ rows: [ThreadViewport.Row], in index: TimelineFeedIndex) -> Bool {
        for row in rows.sorted(by: { $0.top < $1.top }) {
            if window.keep(row.id, in: index) {
                edgeVisible = false
                return true
            }
        }
        return false
    }

    private func restore(_ rows: [ThreadViewport.Row], in index: TimelineFeedIndex) {
        let retained = rows.filter { row in
            row.visibleFraction > 0 && index.position(of: row.id).map(window.range.contains) == true
        }.sorted { $0.top < $1.top }
        if retained.isEmpty {
            slideAnchor = nil
        } else {
            schedule(.restore(retained))
        }
    }

    private func queueJump(in index: TimelineFeedIndex) {
        window.jumpToLatest(in: index)
        edgeVisible = false
        unseenCount = 0
        schedule(.latest(animated: true))
    }

    private func schedule(_ destination: Scroll.Destination) {
        if case .restore(let rows) = destination {
            slideAnchor = ThreadViewportRestoration.anchor(in: rows)
        } else {
            slideAnchor = nil
        }
        generation += 1
        scroll = Scroll(generation: generation, destination: destination)
    }
}
