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
        didRender: @escaping (ConversationID?) -> Void
    ) -> NSWindow {
        let size = CGSize.desktop
        let view = sample.host(ObservedSplitShell(didRender: didRender))
            .environment(\.remoteImageStore, imageStore)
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
    static func timelineDocument(in view: NSView) -> NSView? {
        if let document = (view as? NSScrollView)?.documentView {
            return document
        }
        return view.subviews.compactMap { timelineDocument(in: $0) }.max { $0.bounds.height < $1.bounds.height }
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
