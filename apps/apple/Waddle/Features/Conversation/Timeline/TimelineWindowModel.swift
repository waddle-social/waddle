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
            case reveal(String, loaded: Bool)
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
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var scrollingGeneration: Int?
    @ObservationIgnored private var revision: UInt64?
    @ObservationIgnored private var newestID: String?
    @ObservationIgnored private var renderedIDs: [String] = []
    @ObservationIgnored private var protectedID: String?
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
        visibleRows: [ThreadViewport.Row] = [], reveal request: String? = nil, unread anchor: String? = nil
    ) {
        _ = invalidation
        let index = timeline.feedIndex
        if revision != timeline.revision || (window.isHeld && protectedID != focus) {
            updatePublication(timeline, visibleRows: visibleRows, protecting: focus)
        }
        let requestChanged = revealRequest != request
        let anchorChanged = unreadAnchor != anchor
        revealRequest = request
        unreadAnchor = anchor
        if requestChanged, let request {
            let loaded = window.center(on: request, in: index)
            if !window.isFollowingLatest { edgeVisible = false }
            schedule(.reveal(request, loaded: loaded))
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
        jump(in: index, animated: true)
        invalidation += 1
    }

    func slide(_ direction: TimelineWindow.Direction, in index: TimelineFeedIndex, visibleRows: [ThreadViewport.Row]) {
        guard canSlide, window.slide(direction, in: index) else { return }
        edgeVisible = false
        restore(visibleRows, in: index)
        invalidation += 1
    }

    func keepVisibleRows(_ rows: [ThreadViewport.Row], in index: TimelineFeedIndex) {
        guard canSlide, !window.isHeld, keep(rows, in: index) else { return }
        restore(rows, in: index)
        invalidation += 1
    }

    func focus(_ id: String, in index: TimelineFeedIndex, visibleRows: [ThreadViewport.Row]) {
        guard canSlide, let position = index.position(of: id), window.range.contains(position) else { return }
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

    func endScrolling(_ scroll: Scroll) {
        if scrollingGeneration == scroll.generation { scrollingGeneration = nil }
    }

    static func requestAfterHandling(_ target: String, current: String?) -> String? {
        current == target ? nil : current
    }

    private var canSlide: Bool { scroll == nil && scrollingGeneration == nil }

    private func updatePublication(
        _ timeline: ConversationTimeline, visibleRows: [ThreadViewport.Row], protecting focus: String?
    ) {
        let index = timeline.feedIndex
        let wasAtEdge = isAtLiveEdge
        let oldWindow = window
        let oldNewest = newestID
        let opening = revision == nil
        let published = revision != timeline.revision
        revision = timeline.revision
        newestID = index.ids.last
        protectedID = focus
        window.resolve(in: index, protecting: Set(focus.map { [$0] } ?? []))
        if !window.isFollowingLatest { edgeVisible = false }

        if index.isEmpty { unseenCount = 0 }
        guard !opening else { return }
        if newestID != oldNewest, !index.isEmpty, focus == nil, scroll == nil,
           (window.isFollowingLatest && wasAtEdge) || timeline.feedItem(at: index.count - 1).isMine {
            if !wasAtEdge {
                jump(in: index, animated: oldNewest != nil)
            } else {
                unseenCount = 0
                // Already at the end: the scroll view keeps its end as the content grows, so
                // this only has to settle there. An animated scroll to a row that is not
                // built yet lands short of it.
                schedule(.latest(animated: false))
            }
            return
        }
        if newestID != oldNewest, let oldNewest, let position = index.position(of: oldNewest) {
            for offset in (position + 1)..<index.count where timeline.feedItem(at: offset).countsAsUnread {
                unseenCount += 1
            }
        }

        guard canSlide else { return }
        let slid = published && !window.isHeld && keep(visibleRows, in: index)
        if slid || !index.ids[window.range].elementsEqual(renderedIDs)
            || oldWindow.reachesOldest != window.reachesOldest
            || oldWindow.reachesLatest != window.reachesLatest
            || oldWindow.isFollowingLatest != window.isFollowingLatest {
            restore(visibleRows, in: index)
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

    private func jump(in index: TimelineFeedIndex, animated: Bool) {
        window.jumpToLatest(in: index)
        unseenCount = 0
        schedule(.latest(animated: animated))
    }

    private func schedule(_ destination: Scroll.Destination) {
        if case .restore(let rows) = destination {
            slideAnchor = rows.first
        } else {
            slideAnchor = nil
        }
        generation += 1
        scroll = Scroll(generation: generation, destination: destination)
    }
}
