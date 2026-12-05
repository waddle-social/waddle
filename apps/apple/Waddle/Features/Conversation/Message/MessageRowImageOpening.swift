import Observation
import WaddleKit
import SwiftUI

/// One gallery action per timeline, so identical entries do not get a new callback.
@MainActor
@Observable
final class TimelineOpenImage: Equatable {
    var selection: MediaGallery.Image.ID?
    private let action: ((MediaGallery.Image.ID) -> Void)?

    init(action: ((MediaGallery.Image.ID) -> Void)? = nil) {
        self.action = action
    }

    func open(_ id: MediaGallery.Image.ID) {
        if let action {
            action(id)
        } else {
            selection = id
        }
    }

    nonisolated static func == (lhs: TimelineOpenImage, rhs: TimelineOpenImage) -> Bool { lhs === rhs }
}

extension EnvironmentValues {
    var timelineOpenImage: TimelineOpenImage? {
        get { self[TimelineOpenImageKey.self] }
        set { self[TimelineOpenImageKey.self] = newValue }
    }
}

private enum TimelineOpenImageKey: EnvironmentKey {
    static let defaultValue: TimelineOpenImage? = nil
}

/// Compatibility for rows whose caller owns the gallery. As before, the
/// callback must do the same thing each time that caller constructs the row.
struct MessageRowImageOpening: ViewModifier {
    @State private var opening: TimelineOpenImage

    init(action: @escaping (MediaGallery.Image.ID) -> Void) {
        _opening = State(initialValue: TimelineOpenImage(action: action))
    }

    func body(content: Content) -> some View {
        content.environment(\.timelineOpenImage, opening)
    }
}
