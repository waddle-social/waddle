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
        var appendActions: ((NSMenu) -> Void)?

        override func hitTest(_ point: NSPoint) -> NSView? {
            guard let window, let event = window.currentEvent, isSecondaryClick(event), event.window === window else {
                return nil
            }
            return super.hitTest(point)
        }

        // A secondary click opens a menu without transferring text focus to the overlay.
        override var acceptsFirstResponder: Bool { false }

        override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
            event.map(isSecondaryClick) ?? false
        }

        override func menu(for event: NSEvent) -> NSMenu? {
            guard isSecondaryClick(event), let appendActions else { return nil }
            let menu = NSMenu()
            menu.autoenablesItems = false
            appendSelectionItems(to: menu, at: convert(event.locationInWindow, from: nil))
            appendActions(menu)
            return menu
        }

        override func mouseDown(with event: NSEvent) {
            guard let menu = menu(for: event) else { return super.mouseDown(with: event) }
            NSMenu.popUpContextMenu(menu, with: event, for: self)
        }

        private func appendSelectionItems(to menu: NSMenu, at location: NSPoint) {
            let action = #selector(NSText.copy(_:))
            let copy = NSMenuItem(title: "Copy", action: action, keyEquivalent: "")
            copy.isEnabled = false
            menu.addItem(copy)
            // Copy goes to the active selection's responder, even if the click is on a different message.
            guard let responder = window?.firstResponder as? NSView, (responder as? NSTextView)?.isEditable != true,
                  NSApp.target(forAction: action, to: responder, from: copy) != nil
            else { return }
            copy.target = responder
            let validated = (responder as? NSMenuItemValidation)?.validateMenuItem(copy)
                ?? (responder as? NSUserInterfaceValidations)?.validateUserInterfaceItem(copy)
            let selected = responder.accessibilitySelectedText()
            copy.isEnabled = validated != false && selected?.isEmpty != true
            if copy.isEnabled, let selected, !selected.isEmpty {
                menu.addItem(MessageNativeMenuItem(title: "Look Up") { [weak self] in
                    self?.showDefinition(for: NSAttributedString(string: selected), at: location)
                })
            }
        }

        private func isSecondaryClick(_ event: NSEvent) -> Bool {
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
