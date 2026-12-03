#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
@testable import Waddle

/// Hosts the split shell in a real window so SwiftUI installs the AppKit toolbar.
@MainActor
enum HostedSplitShell {
    static func makeWindow(
        for sample: SampleSession, imageStore: RemoteImageStore = .shared,
        timelineDidRender: TimelineRenderObserver? = nil,
        didRender: @escaping (ConversationID?) -> Void
    ) -> NSWindow {
        let size = CGSize.desktop
        let view = sample.host(ObservedSplitShell(didRender: didRender))
            .environment(\.remoteImageStore, imageStore)
            .environment(\.timelineDidRender, timelineDidRender)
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
            view.layoutSubtreeIfNeeded()
            view.displayIfNeeded()
            CATransaction.flush()
            _ = RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.001))
            let isSettled = didRender() && !hasPendingLayout(view)
            if isSettled && wasSettled { return true }
            wasSettled = isSettled
        } while ContinuousClock.now < deadline
        return false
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
        let clip = scrollView.contentView
        let document = clip.documentRect
        // The ends lie beyond the document by the insets: the toolbar and the composer cover them.
        let insets = scrollView.contentInsets
        let minimum = document.minY - (clip.isFlipped ? insets.top : insets.bottom)
        let maximum = max(minimum, document.maxY + (clip.isFlipped ? insets.bottom : insets.top) - clip.bounds.height)
        let towardMinimum = (edge == .top) == clip.isFlipped
        let target = towardMinimum ? min(minimum + inset, maximum) : max(maximum - inset, minimum)
        clip.scroll(to: NSPoint(x: clip.bounds.minX, y: target))
        scrollView.reflectScrolledClipView(clip)
    }

    static func scrollTimeline(_ scrollView: NSScrollView, toward edge: VerticalEdge, by distance: CGFloat) {
        let clip = scrollView.contentView
        let towardMinimum = (edge == .top) == clip.isFlipped
        let offset = towardMinimum ? -distance : distance
        let target = NSPoint(x: clip.bounds.minX, y: clip.bounds.minY + offset)
        clip.scroll(to: target)
        scrollView.reflectScrolledClipView(clip)
    }

    static func timelineRowFrames(in measurements: ThreadViewportMeasurements) -> [ThreadViewport.Row] {
        measurements.rows.sorted { $0.top == $1.top ? $0.id < $1.id : $0.top < $1.top }
    }

    static func accessibilityElement(_ identifier: String, in root: NSView) -> (any NSAccessibilityProtocol)? {
        var visited = Set<ObjectIdentifier>()
        func find(_ node: Any) -> (any NSAccessibilityProtocol)? {
            guard let node = node as? any NSAccessibilityProtocol,
                  visited.insert(ObjectIdentifier(node)).inserted else { return nil }
            if node.accessibilityIdentifier() == identifier { return node }
            for child in node.accessibilityChildren() ?? [] {
                if let found = find(child) { return found }
            }
            return nil
        }
        return find(root)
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
