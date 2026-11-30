import Foundation
import Testing
import WaddleKit

struct MessageMediaVisibilityTests {
    private let viewport = CGSize(width: 480, height: 420)

    @Test func farBelowViewportMediaWaitsUntilItScrollsIntoView() {
        let frame = CGRect(x: 48, y: 3_200, width: 320, height: 200)

        #expect(!MessageMediaVisibility.allowsLoad(frame: frame, viewportSize: viewport))
        #expect(!MessageMediaVisibility.allowsLoad(frame: frame.offsetBy(dx: 0, dy: -2_780), viewportSize: viewport))
        #expect(MessageMediaVisibility.allowsLoad(frame: frame.offsetBy(dx: 0, dy: -2_790), viewportSize: viewport))
    }

    @Test func unavailableViewportAllowsRealizedMediaToLoad() {
        let frame = CGRect(x: 48, y: 160, width: 320, height: 200)

        #expect(MessageMediaVisibility.allowsLoad(frame: frame, viewportSize: nil))
        #expect(MessageMediaVisibility.allowsLoad(frame: frame, viewportSize: .zero))
    }
}
