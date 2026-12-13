import SwiftUI

extension EnvironmentValues {
    var timelineKeepsNewestRowsLive: Bool {
        get { self[TimelineLiveRowsKey.self] }
        set { self[TimelineLiveRowsKey.self] = newValue }
    }
}

private enum TimelineLiveRowsKey: EnvironmentKey {
    #if os(macOS)
    static let defaultValue = UserDefaults.standard.object(forKey: "TimelineLiveRows") as? Bool ?? true
    #else
    static let defaultValue = UserDefaults.standard.bool(forKey: "TimelineLiveRows")
    #endif
}
