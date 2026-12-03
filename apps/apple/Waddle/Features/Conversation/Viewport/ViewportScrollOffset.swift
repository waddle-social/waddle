import SwiftUI

#if os(macOS)
import AppKit
fileprivate typealias ScrollProbeView = NSView
#else
import UIKit
fileprivate typealias ScrollProbeView = UIView
#endif

@MainActor
final class ViewportScrollOffset {
    fileprivate weak var view: ScrollProbeView?

    // The probe belongs to the scroll content, so nested timelines each find their own scroll view.
    var probe: some View {
        ScrollOffsetProbe(offset: self)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }

    func move(by delta: CGFloat) -> Bool {
        #if os(macOS)
        guard let scrollView = view?.enclosingScrollView else { return false }
        let clip = scrollView.contentView
        let before = clip.bounds
        let proposed = before.offsetBy(dx: 0, dy: clip.isFlipped ? delta : -delta)
        let y = clip.constrainBoundsRect(proposed).minY
        clip.scroll(to: NSPoint(x: before.minX, y: y))
        scrollView.reflectScrolledClipView(clip)
        return clip.bounds.minY != before.minY
        #else
        var ancestor = view?.superview
        while let view = ancestor, !(view is UIScrollView) { ancestor = view.superview }
        guard let scrollView = ancestor as? UIScrollView else { return false }
        let before = scrollView.contentOffset
        let insets = scrollView.adjustedContentInset
        let minimum = -insets.top
        let maximum = max(minimum, scrollView.contentSize.height + insets.bottom - scrollView.bounds.height)
        let offset = CGPoint(x: before.x, y: min(maximum, max(minimum, before.y + delta)))
        scrollView.setContentOffset(offset, animated: false)
        return scrollView.contentOffset.y != before.y
        #endif
    }
}

private struct ScrollOffsetProbe {
    let offset: ViewportScrollOffset
}

#if os(macOS)
extension ScrollOffsetProbe: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView { ScrollOffsetMarker() }

    func updateNSView(_ view: NSView, context: Context) {
        offset.view = view
    }
}

private final class ScrollOffsetMarker: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}
#else
extension ScrollOffsetProbe: UIViewRepresentable {
    func makeUIView(context: Context) -> UIView {
        let view = UIView()
        view.isUserInteractionEnabled = false
        return view
    }

    func updateUIView(_ view: UIView, context: Context) {
        offset.view = view
    }
}
#endif
