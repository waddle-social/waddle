#if os(macOS)
import AppKit
import SwiftUI
import XCTest
import WaddleKit
@testable import Waddle

/// Hosts the split shell in a real window so SwiftUI installs the AppKit toolbar.
@MainActor
enum HostedSplitShell {
    /// Host a media slot in a real viewport without building a whole conversation.
    static func withScrollWindow(
        _ content: some View, check: (NSView, NSScrollView) throws -> Void
    ) throws {
        let window = NSWindow(
            contentRect: CGRect(x: -20_000, y: -20_000, width: 240, height: 320),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: ScrollView { content }.frame(width: 240, height: 320))
        window.orderFront(nil)
        defer { close(window) }
        let view = try XCTUnwrap(window.contentView)
        XCTAssertTrue(settleLayout(of: view) { true })
        try check(view, XCTUnwrap(timelineScrollView(in: view)))
    }

    static func makeWindow(
        for sample: SampleSession, imageStore: RemoteImageStore = .shared,
        timelineKeepsNewestRowsLive: Bool = false,
        timelineRowProbe: TimelineRowProbe? = nil, timelineDidRender: TimelineRenderObserver? = nil,
        timelineScrollDidRender: TimelineScrollObserver? = nil,
        didRender: @escaping (ConversationID?) -> Void
    ) -> NSWindow {
        let size = CGSize.desktop
        let view = sample.host(ObservedSplitShell(didRender: didRender), timelineKeepsNewestRowsLive: timelineKeepsNewestRowsLive)
            .environment(\.remoteImageStore, imageStore)
            .environment(\.timelineDidRender, timelineDidRender)
            .environment(\.timelineRowProbe, timelineRowProbe)
            .environment(\.timelineScrollDidRender, timelineScrollDidRender)
            .frame(width: size.width, height: size.height)
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size), styleMask: [.titled, .fullSizeContentView],
            backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: view)
        window.setContentSize(size)
        placeOffScreen(window)
        return window
    }

    /// Takes the shell out of its window before closing it. A closed window that still
    /// holds a large mounted shell disturbs the layout of the next test's window.
    static func close(_ window: NSWindow) {
        window.contentViewController = nil
        window.close()
        _ = RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.05))
    }

    /// A second quiet pass catches layout invalidated by SwiftUI after the first pass.
    static func settleLayout(of view: NSView, until didRender: () -> Bool) -> Bool {
        let deadline = ContinuousClock.now + .seconds(30)
        var wasSettled = false
        repeat {
            flushLayout(of: view)
            let isSettled = didRender() && !hasPendingLayout(view)
            if isSettled && wasSettled { return true }
            wasSettled = isSettled
        } while ContinuousClock.now < deadline
        return false
    }

    static func flushLayout(of view: NSView) {
        view.layoutSubtreeIfNeeded()
        view.displayIfNeeded()
        CATransaction.flush()
        _ = RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.001))
    }

    /// A loaded timeline extends farther than the sidebar or composer.
    static func timelineScrollView(in view: NSView) -> NSScrollView? {
        if let scrollView = view as? NSScrollView, scrollView.documentView != nil {
            return scrollView
        }
        return view.subviews.compactMap { timelineScrollView(in: $0) }.max {
            ($0.documentView?.bounds.height ?? 0) < ($1.documentView?.bounds.height ?? 0)
        }
    }

    static func scrollTimeline(_ scrollView: NSScrollView, to edge: VerticalEdge, inset: CGFloat = 0) {
        let limits = timelineScrollLimits(in: scrollView)
        let towardMinimum = (edge == .top) == scrollView.contentView.isFlipped
        let target = towardMinimum
            ? min(limits.lowerBound + inset, limits.upperBound)
            : max(limits.upperBound - inset, limits.lowerBound)
        scrollTimeline(scrollView, toOffset: target)
    }

    static func timelineScrollLimits(in scrollView: NSScrollView) -> ClosedRange<CGFloat> {
        let clip = scrollView.contentView
        let document = clip.documentRect
        // The ends lie beyond the document by the insets: the toolbar and the composer cover them.
        let insets = scrollView.contentInsets
        let minimum = document.minY - (clip.isFlipped ? insets.top : insets.bottom)
        let maximum = max(minimum, document.maxY + (clip.isFlipped ? insets.bottom : insets.top) - clip.bounds.height)
        return minimum...maximum
    }

    static func scrollTimeline(_ scrollView: NSScrollView, toOffset offset: CGFloat) {
        let clip = scrollView.contentView
        clip.scroll(to: NSPoint(x: clip.bounds.minX, y: offset))
        scrollView.reflectScrolledClipView(clip)
    }

    static func hasPendingLayout(_ view: NSView) -> Bool {
        view.needsLayout || view.subviews.contains(where: hasPendingLayout)
    }
}

/// Confirms the shell saw the selection before the test checks for quiet layout.
private struct ObservedSplitShell: View {
    @Environment(NavigationModel.self) private var navigation
    let didRender: (ConversationID?) -> Void

    var body: some View {
        SplitShell()
            .onChange(of: navigation.selection, initial: true) { _, selection in didRender(selection) }
    }
}
#endif
