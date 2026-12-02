#if os(macOS)
import XCTest
@testable import Waddle

final class UpdateChannelTests: XCTestCase {
    func testReleaseSeesOnlyTheDefaultFeedChannel() {
        XCTAssertEqual(UpdateChannel.release.additionalFeedChannels, [])
    }

    func testUnstableAddsTheUnstableFeedChannel() {
        XCTAssertEqual(UpdateChannel.unstable.additionalFeedChannels, ["unstable"])
    }

    @MainActor
    func testAnInstallStartsOnReleaseAndKeepsItsChoice() throws {
        let suite = "update-channel-tests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let preferences = Preferences(defaults: defaults)
        XCTAssertEqual(preferences.updateChannel, .release)
        preferences.updateChannel = .unstable

        XCTAssertEqual(defaults.string(forKey: "waddle.apple.update-channel"), "unstable")
        XCTAssertEqual(Preferences(defaults: defaults).updateChannel, .unstable)
    }

    @MainActor
    func testAnUnknownSavedChannelFallsBackToRelease() throws {
        let suite = "update-channel-tests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        defaults.set("nightly", forKey: "waddle.apple.update-channel")

        XCTAssertEqual(Preferences(defaults: defaults).updateChannel, .release)
    }
}
#endif
