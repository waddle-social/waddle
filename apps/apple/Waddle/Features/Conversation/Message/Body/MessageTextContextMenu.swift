#if os(macOS)
import AppKit
import SwiftUI

/// Marks one selectable Text in SwiftUI's AppKit hierarchy.
struct MessageTextContextMenu: NSViewRepresentable {
    let menu: MessageContextMenu

    func makeNSView(context: Context) -> Region {
        _ = Monitor.shared
        return Region()
    }

    func updateNSView(_ region: Region, context: Context) {
        region.appendActions = menu.appendItems(to:)
    }

    /// The text view may reuse its menu, so the row's items only live for the duration of `use`.
    static func withMergedMenu<Result>(for event: NSEvent, _ use: (NSMenu, NSView) -> Result) -> Result? {
        guard event.type == .rightMouseDown || (event.type == .leftMouseDown && event.modifierFlags.contains(.control)),
              let content = event.window?.contentView,
              let hit = content.hitTest(content.superview?.convert(event.locationInWindow, from: nil) ?? event.locationInWindow),
              let append = owner(of: hit)?.appendActions,
              let menu = hit.menu(for: event),
              menu.items.contains(where: { $0.action == #selector(NSText.copy(_:)) })
        else { return nil }

        let systemItemCount = menu.items.count
        append(menu)
        let messageItems = menu.items.dropFirst(systemItemCount)
        defer {
            for item in messageItems where item.menu === menu {
                menu.removeItem(item)
            }
        }
        return use(menu, hit)
    }

    private static func owner(of hit: NSView) -> Region? {
        guard let parent = hit.superview, isSelectionView(hit) else { return nil }
        // SwiftUI mounts Text's selection view beside the platform host of its
        // background marker. Pair them in their common parent, even while it scrolls.
        let frame = hit.convert(hit.bounds, to: parent)
        let peers = parent.subviews.filter { $0.frame == frame }
        guard peers.filter(isSelectionView).count == 1 else { return nil }
        let markers = peers.flatMap(\.subviews).compactMap { $0 as? Region }
        guard markers.count == 1 else { return nil }
        return markers.first
    }

    private static func isSelectionView(_ view: NSView) -> Bool {
        // Native editors supply their own menus, including the composer.
        !(view is NSText) && view.responds(to: #selector(NSText.copy(_:)))
    }

    final class Region: NSView {
        var appendActions: ((NSMenu) -> Void)?

        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }

    @MainActor
    private final class Monitor {
        static let shared = Monitor()
        private let token: Any?

        private init() {
            token = NSEvent.addLocalMonitorForEvents(matching: [.rightMouseDown, .leftMouseDown]) { event in
                let shown: Void? = MainActor.assumeIsolated {
                    withMergedMenu(for: event) { menu, hit in
                        NSMenu.popUpContextMenu(menu, with: event, for: hit)
                    }
                }
                return shown == nil ? event : nil
            }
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
