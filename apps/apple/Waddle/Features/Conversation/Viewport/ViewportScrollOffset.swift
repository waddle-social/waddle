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
    private var hold: Task<Void, Never>?

    // The probe belongs to the scroll content, so nested timelines each find their own scroll view.
    var probe: some View {
        ScrollOffsetProbe(offset: self)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }

    /// Puts the viewport at an end of the content and keeps it there for a few frames. A
    /// scroll to the newest row lands on estimated heights; as the lazy rows around it
    /// are built the content grows and the end moves away.
    func pin(to edge: VerticalEdge) {
        let apply: @MainActor () -> Void = { [weak self] in
            #if os(macOS)
            guard let scrollView = self?.view?.enclosingScrollView else { return }
            let clip = scrollView.contentView
            let document = clip.documentRect
            let maximum = max(document.minY, document.maxY - clip.bounds.height)
            let y = (edge == .top) == clip.isFlipped ? document.minY : maximum
            guard clip.bounds.minY != y else { return }
            clip.scroll(to: NSPoint(x: clip.bounds.minX, y: y))
            scrollView.reflectScrolledClipView(clip)
            #else
            var ancestor = self?.view?.superview
            while let view = ancestor, !(view is UIScrollView) { ancestor = view.superview }
            guard let scrollView = ancestor as? UIScrollView, !scrollView.isTracking else { return }
            let insets = scrollView.adjustedContentInset
            let minimum = -insets.top
            let maximum = max(minimum, scrollView.contentSize.height + insets.bottom - scrollView.bounds.height)
            let y = edge == .top ? minimum : maximum
            guard scrollView.contentOffset.y != y else { return }
            scrollView.setContentOffset(CGPoint(x: scrollView.contentOffset.x, y: y), animated: false)
            #endif
        }
        apply()
        keep(apply)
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
        keep { [weak scrollView] in
            guard let scrollView else { return }
            let clip = scrollView.contentView
            guard clip.bounds.minY != y else { return }
            clip.scroll(to: NSPoint(x: clip.bounds.minX, y: y))
            scrollView.reflectScrolledClipView(clip)
        }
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
        keep { [weak scrollView] in
            guard let scrollView, scrollView.contentOffset.y != offset.y, !scrollView.isTracking else { return }
            scrollView.setContentOffset(CGPoint(x: scrollView.contentOffset.x, y: offset.y), animated: false)
        }
        return scrollView.contentOffset.y != before.y
        #endif
    }
}

extension ViewportScrollOffset {
    /// SwiftUI can still be carrying out the scroll that brought the row on screen, and
    /// puts the offset back on its next layout passes. Write it again for a few frames.
    fileprivate func keep(_ reassert: @escaping @MainActor () -> Void) {
        hold?.cancel()
        hold = Task { @MainActor in
            for _ in 0..<6 {
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled else { return }
                reassert()
            }
        }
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
