import Foundation

/// Decides when an Inbox media slot can start loading from its scroll geometry.
public enum MessageMediaVisibility {
    public static func allowsLoad(frame: CGRect, viewportSize: CGSize?) -> Bool {
        let viewport = CGRect(origin: .zero, size: viewportSize ?? .zero)
        // A realized slot can load if SwiftUI cannot measure its viewport.
        return viewport.isEmpty || !frame.intersection(viewport).isEmpty
    }
}
