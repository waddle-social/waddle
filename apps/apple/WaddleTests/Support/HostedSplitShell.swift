#if os(macOS)
import AppKit
import QuartzCore
import SwiftUI
import WaddleKit
@testable import Waddle

@MainActor
func hostSplitShell(_ view: some View, size: CGSize = .desktop) -> NSWindow {
    let window = NSWindow(
        contentRect: CGRect(origin: .zero, size: size), styleMask: [.titled, .fullSizeContentView],
        backing: .buffered, defer: false
    )
    window.isReleasedWhenClosed = false
    window.contentViewController = NSHostingController(rootView: view.frame(width: size.width, height: size.height))
    window.setContentSize(size)
    placeOffScreen(window)
    return window
}

/// A second quiet pass catches layout that SwiftUI invalidates after the first pass.
@MainActor
func settleLayout(of view: NSView, until didRender: () -> Bool) -> Bool {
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

@MainActor
func hasPendingLayout(_ view: NSView) -> Bool {
    view.needsLayout || view.subviews.contains(where: hasPendingLayout)
}

/// Confirms the shell saw the selection before the test checks for quiet layout.
struct ObservedSplitShell: View {
    @Environment(NavigationModel.self) private var navigation
    let didRender: (ConversationID?) -> Void

    var body: some View {
        SplitShell()
            .onChange(of: navigation.selection, initial: true) { _, selection in didRender(selection) }
    }
}
#endif
