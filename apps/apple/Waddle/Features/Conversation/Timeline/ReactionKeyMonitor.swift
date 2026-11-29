#if os(macOS)
import AppKit
import SwiftUI

/// Observe reaction bindings before AppKit dispatches them to the current responder.
struct ReactionKeyMonitor: NSViewRepresentable {
    @MainActor
    final class FocusOwner {
        fileprivate weak var anchor: NSView?

        var ownsFirstResponder: Bool {
            guard let anchor, let window = anchor.window else { return false }
            guard let responder = window.firstResponder, responder !== window else { return true }
            // SwiftUI dispatches timeline keys through a hosting ancestor.
            // Embedded native controls take AppKit focus directly.
            return (responder as? NSView).map { anchor.isDescendant(of: $0) } ?? false
        }
    }

    let focusOwner: FocusOwner
    let handle: ((NSEvent, NSWindow) -> Bool)?

    func makeNSView(context: Context) -> MonitorView {
        let view = MonitorView()
        focusOwner.anchor = view
        return view
    }

    func updateNSView(_ view: MonitorView, context: Context) {
        view.handle = handle
        view.updateMonitoring()
    }

    static func dismantleNSView(_ view: MonitorView, coordinator: ()) {
        view.stopMonitoring()
    }

    final class MonitorView: NSView {
        var handle: ((NSEvent, NSWindow) -> Bool)?
        private var token: Any?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            updateMonitoring()
        }

        func updateMonitoring() {
            guard window != nil, handle != nil else {
                stopMonitoring()
                return
            }
            guard token == nil else { return }
            token = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
                guard let self, let window, let target = event.window,
                      target === window || target.sheetParent === window
                else { return event }
                return handle?(event, window) == true ? nil : event
            }
        }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        func stopMonitoring() {
            if let token { NSEvent.removeMonitor(token) }
            token = nil
        }
    }
}
#endif
