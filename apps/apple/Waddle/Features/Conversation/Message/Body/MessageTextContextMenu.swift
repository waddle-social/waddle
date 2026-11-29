#if os(macOS)
import AppKit
import SwiftUI

/// SwiftUI owns text drawing, links and selection. This view only marks
/// the area where the row's actions belong in the native text menu.
struct MessageTextContextMenu: NSViewRepresentable {
    let menu: MessageContextMenu

    func makeNSView(context: Context) -> Region {
        let region = Region()
        Monitor.shared.regions.add(region)
        return region
    }

    func updateNSView(_ region: Region, context: Context) {
        region.appendActions = menu.appendItems(to:)
    }

    static func dismantleNSView(_ region: Region, coordinator: ()) {
        Monitor.shared.regions.remove(region)
    }

    /// The text view may reuse its menu, so the row's items only live for the duration of `use`.
    static func withMergedMenu<Result>(for event: NSEvent, _ use: (NSMenu, NSView) -> Result) -> Result? {
        guard event.type == .rightMouseDown || event.modifierFlags.contains(.control),
              let window = event.window, let content = window.contentView,
              let region = Monitor.shared.regions.allObjects.first(where: {
                  $0.window === window
                      && $0.bounds.intersection($0.visibleRect).contains($0.convert(event.locationInWindow, from: nil))
              }),
              let append = region.appendActions,
              let hit = content.hitTest(content.superview?.convert(event.locationInWindow, from: nil) ?? event.locationInWindow),
              hit.responds(to: #selector(NSText.copy(_:))),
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

    final class Region: NSView {
        var appendActions: ((NSMenu) -> Void)?

        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }

    @MainActor
    private final class Monitor {
        static let shared = Monitor()
        let regions = NSHashTable<Region>.weakObjects()
        private var token: Any?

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
