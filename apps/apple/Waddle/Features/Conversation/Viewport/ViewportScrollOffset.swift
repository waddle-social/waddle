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

    /// Moves the content by `delta` points. False when there is no scroll view or it
    /// could not move.
    func move(by delta: CGFloat) -> Bool {
        guard let scroller = NativeScroller(view) else { return false }
        let before = scroller.offset
        let target = min(scroller.maximum, max(scroller.minimum, before + delta))
        scroller.offset = target
        // SwiftUI can still be carrying out the scroll that brought the row on screen, and
        // then puts the offset back where it was on a later layout pass. Write it again
        // when that happens; any other change is someone scrolling, and theirs to keep.
        keep { scroller in
            let now = scroller.offset
            if abs(now - target) < 0.5 { return true }
            guard abs(now - before) < 0.5 else { return false }
            scroller.offset = target
            return true
        }
        return scroller.offset != before
    }

    /// Puts the viewport at an end of the content. A scroll to the newest row lands on
    /// estimated heights; as the lazy rows around it are built the content grows and
    /// the end moves away, so follow it for a few frames unless someone scrolls.
    func pin(to edge: VerticalEdge) {
        guard let scroller = NativeScroller(view) else { return }
        var last = scroller.end(edge)
        scroller.offset = last
        keep { scroller in
            guard abs(scroller.offset - last) < 0.5 else { return false }
            last = scroller.end(edge)
            scroller.offset = last
            return true
        }
    }

    /// Runs `step` on the next few frames, until it returns false.
    private func keep(_ step: @escaping @MainActor (NativeScroller) -> Bool) {
        hold?.cancel()
        hold = Task { @MainActor [weak self] in
            for _ in 0..<6 {
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled, let scroller = NativeScroller(self?.view), step(scroller) else { return }
            }
        }
    }
}

/// The platform scroll view around the probe, as one vertical offset that grows downwards.
@MainActor
private struct NativeScroller {
    #if os(macOS)
    private let scrollView: NSScrollView

    init?(_ probe: ScrollProbeView?) {
        guard let scrollView = probe?.enclosingScrollView else { return nil }
        self.scrollView = scrollView
    }

    private var clip: NSClipView { scrollView.contentView }
    private var isFlipped: Bool { clip.isFlipped }

    // The ends lie beyond the document by the insets: the toolbar and the composer cover them.
    var minimum: CGFloat {
        let insets = scrollView.contentInsets
        return isFlipped ? clip.documentRect.minY - insets.top : -(clip.documentRect.maxY + insets.top - clip.bounds.height)
    }

    var maximum: CGFloat {
        let insets = scrollView.contentInsets
        let end = isFlipped
            ? clip.documentRect.maxY + insets.bottom - clip.bounds.height : -(clip.documentRect.minY - insets.bottom)
        return max(minimum, end)
    }

    var offset: CGFloat {
        get { isFlipped ? clip.bounds.minY : -clip.bounds.minY }
        nonmutating set {
            clip.scroll(to: NSPoint(x: clip.bounds.minX, y: isFlipped ? newValue : -newValue))
            scrollView.reflectScrolledClipView(clip)
        }
    }
    #else
    private let scrollView: UIScrollView

    init?(_ probe: ScrollProbeView?) {
        var ancestor = probe?.superview
        while let view = ancestor, !(view is UIScrollView) { ancestor = view.superview }
        guard let scrollView = ancestor as? UIScrollView else { return nil }
        self.scrollView = scrollView
    }

    var minimum: CGFloat { -scrollView.adjustedContentInset.top }

    var maximum: CGFloat {
        max(minimum, scrollView.contentSize.height + scrollView.adjustedContentInset.bottom - scrollView.bounds.height)
    }

    var offset: CGFloat {
        get { scrollView.contentOffset.y }
        nonmutating set {
            // A finger on the content owns the offset.
            guard !scrollView.isTracking else { return }
            scrollView.setContentOffset(CGPoint(x: scrollView.contentOffset.x, y: newValue), animated: false)
        }
    }
    #endif

    func end(_ edge: VerticalEdge) -> CGFloat { edge == .top ? minimum : maximum }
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
