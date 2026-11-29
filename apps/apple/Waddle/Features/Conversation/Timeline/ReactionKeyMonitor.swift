#if os(macOS)
import AppKit
import SwiftUI

/// Observe reaction bindings before AppKit dispatches them to the current responder.
struct ReactionKeyMonitor: NSViewRepresentable {
    let handle: (NSEvent, NSWindow) -> Bool

    func makeNSView(context: Context) -> MonitorView { MonitorView() }

    func updateNSView(_ view: MonitorView, context: Context) {
        view.handle = handle
    }

    static func dismantleNSView(_ view: MonitorView, coordinator: ()) {
        view.stopMonitoring()
    }

    final class MonitorView: NSView {
        var handle: ((NSEvent, NSWindow) -> Bool)?
        private var token: Any?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            stopMonitoring()
            guard window != nil else { return }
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
