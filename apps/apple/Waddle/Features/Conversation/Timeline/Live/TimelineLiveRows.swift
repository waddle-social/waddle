import SwiftUI

extension EnvironmentValues {
    var timelineKeepsNewestRowsLive: Bool {
        get { self[TimelineLiveRowsKey.self] }
        set { self[TimelineLiveRowsKey.self] = newValue }
    }
}

private enum TimelineLiveRowsKey: EnvironmentKey {
    static let defaultValue = UserDefaults.standard.bool(forKey: "TimelineLiveRows")
}
