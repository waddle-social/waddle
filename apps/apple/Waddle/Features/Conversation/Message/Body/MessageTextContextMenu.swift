#if os(macOS)
import AppKit
import SwiftUI

extension EnvironmentValues {
    /// Static renderers can omit the event-only AppKit view.
    @Entry var messageTextContextMenuEnabled = true
}

/// Takes secondary clicks over one selectable text block.
struct MessageTextContextMenu: NSViewRepresentable {
    let menu: MessageContextMenu

    func makeNSView(context: Context) -> Region { Region() }

    func updateNSView(_ region: Region, context: Context) {
        region.appendActions = menu.appendItems(to:)
    }

    final class Region: NSView {
        // Start one monitor when the first overlay joins a window. It serves all message overlays.
        private static let monitor = NSEvent.addLocalMonitorForEvents(matching: [.rightMouseDown, .leftMouseDown]) { event in
            handleSecondaryClick(event)
        }
        private static var hitTestEvent: NSEvent?

        var appendActions: ((NSMenu) -> Void)?
        var presentMenu: (NSMenu, NSEvent, NSView) -> Void = NSMenu.popUpContextMenu(_:with:for:)

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if window != nil { _ = Self.monitor }
        }

        private static func handleSecondaryClick(_ event: NSEvent) -> NSEvent? {
            guard isSecondaryClick(event), let window = event.window, !window.ignoresMouseEvents,
                  window.attachedSheet == nil, NSApp.modalWindow.map({ $0 === window }) ?? true,
                  let region = hitView(for: event, in: window) as? Region,
                  let menu = region.menu(for: event) else { return event }
            region.presentMenu(menu, event, region)
            return nil
        }

        static func hitView(for event: NSEvent, in window: NSWindow) -> NSView? {
            guard event.window === window, let content = window.contentView else { return nil }
            let root = content.superview ?? content
            let point = root.superview?.convert(event.locationInWindow, from: nil) ?? event.locationInWindow
            // Only this hit test can see the overlays. Menu tracking may start a nested event loop.
            let previous = hitTestEvent
            hitTestEvent = isSecondaryClick(event) ? event : nil
            defer { hitTestEvent = previous }
            return root.hitTest(point)
        }

        override func hitTest(_ point: NSPoint) -> NSView? {
            guard let window, let event = Self.hitTestEvent, event.window === window else { return nil }
            let windowPoint = superview?.convert(point, to: nil) ?? point
            // Allow for rounding when hit-testing through multiple coordinate spaces.
            guard abs(windowPoint.x - event.locationInWindow.x) < 0.001,
                  abs(windowPoint.y - event.locationInWindow.y) < 0.001 else { return nil }
            return super.hitTest(point)
        }

        override var acceptsFirstResponder: Bool { false }

        override func menu(for event: NSEvent) -> NSMenu? {
            guard Self.isSecondaryClick(event), let appendActions else { return nil }
            let menu = NSMenu()
            menu.autoenablesItems = false
            // SwiftUI's selectable Text doesn't expose which view owns the selection, so there
            // is no Copy for the selection here: ⌘C copies it, and Copy text copies the message.
            appendActions(menu)
            return menu
        }

        private static func isSecondaryClick(_ event: NSEvent) -> Bool {
            event.type == .rightMouseDown || (event.type == .leftMouseDown && event.modifierFlags.contains(.control))
        }
    }
}

final class MessageNativeMenuItem: NSMenuItem {
    private let perform: () -> Void

    init(title: String, symbol: String = "", perform: @escaping () -> Void) {
        self.perform = perform
        super.init(title: title, action: #selector(invoke), keyEquivalent: "")
        target = self
        if !symbol.isEmpty {
            image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        }
    }

    required init(coder: NSCoder) {
        fatalError("Message menu items are created in code")
    }

    @objc private func invoke() { perform() }
}
#endif
