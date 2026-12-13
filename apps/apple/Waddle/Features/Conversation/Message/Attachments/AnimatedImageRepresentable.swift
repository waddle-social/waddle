import SwiftUI
#if os(iOS)
import UIKit
#elseif os(macOS)
import AppKit
import QuartzCore
#endif

/// Aspect-fit sizing for a platform image view, so it never asks for its
/// intrinsic (pixel) size and fits whatever frame its parent gives it.
enum AnimatedImageLayout {
    /// `natural` scaled to fit the proposal's specified dimensions; an
    /// unspecified proposal gets the natural size.
    static func fittedSize(_ natural: CGSize, in proposal: ProposedViewSize) -> CGSize {
        guard natural.width > 0, natural.height > 0 else { return .zero }
        var scales: [CGFloat] = []
        if let width = proposal.width, width.isFinite {
            scales.append(width / natural.width)
        }
        if let height = proposal.height, height.isFinite {
            scales.append(height / natural.height)
        }
        let scale = max(scales.min() ?? 1, 0)
        return CGSize(width: natural.width * scale, height: natural.height * scale)
    }
}

#if os(iOS)
/// A `UIImageView` showing a decoded image; a UIKit animated image plays by
/// itself. Touches pass through to the SwiftUI view around it.
struct AnimatedImageRepresentable: UIViewRepresentable {
    let image: DecodedAnimatedImage
    /// Reduce Motion is applied when decoding on iOS (one frame).
    let animates: Bool

    func makeUIView(context: Context) -> UIImageView {
        let view = UIImageView()
        view.contentMode = .scaleAspectFit
        view.clipsToBounds = true
        view.isUserInteractionEnabled = false
        view.setContentHuggingPriority(.defaultLow, for: .horizontal)
        view.setContentHuggingPriority(.defaultLow, for: .vertical)
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        view.setContentCompressionResistancePriority(.defaultLow, for: .vertical)
        return view
    }

    func updateUIView(_ view: UIImageView, context: Context) {
        if view.image !== image.image {
            view.image = image.image
        }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView: UIImageView, context: Context) -> CGSize? {
        AnimatedImageLayout.fittedSize(image.size, in: proposal)
    }
}
#elseif os(macOS)
/// Display animated frames only while the image is visible.
struct AnimatedImageRepresentable: NSViewRepresentable {
    let image: DecodedAnimatedImage
    let animates: Bool

    func makeNSView(context: Context) -> PassthroughImageView {
        let view = PassthroughImageView(frame: .zero)
        view.setContentHuggingPriority(.defaultLow, for: .horizontal)
        view.setContentHuggingPriority(.defaultLow, for: .vertical)
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        view.setContentCompressionResistancePriority(.defaultLow, for: .vertical)
        return view
    }

    func updateNSView(_ view: PassthroughImageView, context: Context) {
        view.update(image: image, animates: animates)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: PassthroughImageView, context: Context) -> CGSize? {
        AnimatedImageLayout.fittedSize(image.size, in: proposal)
    }
}

/// Leaves clicks to the surrounding SwiftUI view and frame changes to the compositor.
final class PassthroughImageView: NSView {
    private var playback: Task<Void, Never>?
    private let frameLayer = CALayer()
    private var image: DecodedAnimatedImage?
    private var animates = false

    var isPlaying: Bool { playback != nil }

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        frameLayer.contentsGravity = .resizeAspect
        frameLayer.frame = bounds
        frameLayer.autoresizingMask = [.layerWidthSizable, .layerHeightSizable]
        frameLayer.actions = ["contents": NSNull(), "bounds": NSNull(), "position": NSNull(), "contentsScale": NSNull()]
        layer?.addSublayer(frameLayer)
    }

    required init?(coder _: NSCoder) { nil }

    override func hitTest(_ point: NSPoint) -> NSView? {
        nil
    }

    // The image view this replaces was an image to VoiceOver; a plain view is nothing.
    override func isAccessibilityElement() -> Bool { true }

    override func accessibilityRole() -> NSAccessibility.Role? { .image }

    func update(image: DecodedAnimatedImage, animates: Bool) {
        if self.image?.poster !== image.poster {
            stopPlayback()
            self.image = image
            frameLayer.contents = image.poster
        }
        self.animates = animates
        updatePlayback()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        frameLayer.contentsScale = window?.backingScaleFactor ?? 1
        observeVisibility()
    }

    override func viewDidMoveToSuperview() {
        super.viewDidMoveToSuperview()
        observeVisibility()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        frameLayer.contentsScale = window?.backingScaleFactor ?? 1
    }

    override func viewDidHide() {
        super.viewDidHide()
        stopPlayback()
    }

    override func viewDidUnhide() {
        super.viewDidUnhide()
        updatePlayback()
    }

    override func layout() {
        super.layout()
        frameLayer.frame = bounds
        updatePlayback()
    }

    private func observeVisibility() {
        let center = NotificationCenter.default
        for event in [NSWindow.didChangeOcclusionStateNotification, NSView.frameDidChangeNotification, NSView.boundsDidChangeNotification] {
            center.removeObserver(self, name: event, object: nil)
        }
        defer { updatePlayback() }
        guard let window else { return }
        center.addObserver(self, selector: #selector(visibilityChanged(_:)), name: NSWindow.didChangeOcclusionStateNotification, object: window)

        // Scrolling can clip a retained timeline row without moving or detaching it.
        var ancestor: NSView? = self
        while let view = ancestor {
            center.addObserver(self, selector: #selector(visibilityChanged(_:)), name: NSView.frameDidChangeNotification, object: view)
            if let clip = view as? NSClipView {
                clip.postsBoundsChangedNotifications = true
                center.addObserver(self, selector: #selector(visibilityChanged(_:)), name: NSView.boundsDidChangeNotification, object: clip)
            }
            ancestor = view.superview
        }
    }

    @objc private func visibilityChanged(_: Notification) {
        updatePlayback()
    }

    private func updatePlayback() {
        // A view that does not clip its drawing reports a visible rect that
        // can lie wholly outside its own bounds.
        guard animates, let animation = image?.animation, !isHiddenOrHasHiddenAncestor,
              let window, window.isVisible, window.occlusionState.contains(.visible),
              !visibleRect.intersection(bounds).isEmpty
        else {
            stopPlayback()
            return
        }
        guard playback == nil else { return }

        playback = Task { [weak self] in
            var frames = await animation.batch(startingAt: 0)
            var nextIndex = frames.count % animation.count
            let clock = ContinuousClock()
            var deadline = clock.now
            while !Task.isCancelled, !frames.isEmpty {
                let start = nextIndex
                async let upcoming = animation.batch(startingAt: start)
                // Absolute deadlines keep display work out of the frame delays.
                // Resume from now if an entire batch was late.
                if clock.now - deadline > .milliseconds(100) { deadline = clock.now }
                for frame in frames {
                    guard !Task.isCancelled, self != nil else { return }
                    deadline += .seconds(frame.delay)
                    guard deadline > clock.now else { continue }
                    if let picture = frame.image { self?.frameLayer.contents = picture }
                    do { try await clock.sleep(until: deadline) } catch { return }
                }
                frames = await upcoming
                nextIndex = (start + frames.count) % animation.count
            }
        }
    }

    private func stopPlayback() {
        guard let playback else { return }
        playback.cancel()
        self.playback = nil
        frameLayer.contents = image?.poster
    }
}
#endif
