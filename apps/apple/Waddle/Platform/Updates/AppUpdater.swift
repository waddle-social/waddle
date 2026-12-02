#if WADDLE_UPDATER
import Observation
import Sparkle

/// Self-update for the Developer ID build, through Sparkle's standard window.
/// It checks the feed once at launch and on request; the App Store build is
/// updated by Apple and compiles none of this.
@MainActor
@Observable
final class AppUpdater: NSObject {
    static let shared = AppUpdater()

    /// False while a check or an install is under way.
    private(set) var canCheckForUpdates = false

    @ObservationIgnored private var controller: SPUStandardUpdaterController?
    @ObservationIgnored private var canCheckObservation: NSKeyValueObservation?
    @ObservationIgnored private var channel: () -> UpdateChannel = { .release }
    @ObservationIgnored private var isCallLive: () -> Bool = { false }
    /// A launch prompt held back by a call, shown when the call ends.
    @ObservationIgnored private var isHoldingPrompt = false

    /// Starts Sparkle and runs the launch check. A check that fails or finds
    /// nothing shows nothing.
    func start(channel: @escaping () -> UpdateChannel, isCallLive: @escaping () -> Bool) {
        guard controller == nil else { return }
        self.channel = channel
        self.isCallLive = isCallLive
        let controller = SPUStandardUpdaterController(startingUpdater: false, updaterDelegate: self, userDriverDelegate: self)
        self.controller = controller
        canCheckObservation = controller.updater.observe(\.canCheckForUpdates, options: [.initial, .new]) { [weak self] updater, _ in
            let canCheck = updater.canCheckForUpdates
            MainActor.assumeIsolated { self?.canCheckForUpdates = canCheck }
        }
        // Sparkle checks as it starts when a check is overdue, and one is
        // overdue whenever it has no record of the last: so every launch
        // checks, whatever the interval.
        UserDefaults.standard.removeObject(forKey: Self.lastCheckTimeKey)
        controller.startUpdater()
    }

    /// Sparkle's `SULastCheckTimeKey`.
    private static let lastCheckTimeKey = "SULastCheckTime"

    /// The menu's check: always answers, with the update, "up to date" or the error.
    func checkForUpdates() {
        controller?.checkForUpdates(nil)
    }

    private func showHeldPromptAfterCall() {
        guard isHoldingPrompt else { return }
        let isLive = withObservationTracking(isCallLive) {
            Task { @MainActor [weak self] in self?.showHeldPromptAfterCall() }
        }
        guard !isLive else { return }
        isHoldingPrompt = false
        // Sparkle keeps the found update pending; a check brings it forward.
        checkForUpdates()
    }
}

extension AppUpdater: SPUUpdaterDelegate {
    func allowedChannels(for updater: SPUUpdater) -> Set<String> {
        channel().additionalFeedChannels
    }
}

extension AppUpdater: @preconcurrency SPUStandardUserDriverDelegate {
    var supportsGentleScheduledUpdateReminders: Bool { true }

    /// "Install and Relaunch" must not be one click away during a call.
    func standardUserDriverShouldHandleShowingScheduledUpdate(_ update: SUAppcastItem, andInImmediateFocus immediateFocus: Bool) -> Bool {
        !isCallLive()
    }

    func standardUserDriverWillHandleShowingUpdate(_ handleShowingUpdate: Bool, forUpdate update: SUAppcastItem, state: SPUUserUpdateState) {
        // A manual check during the call shows the update itself.
        isHoldingPrompt = !handleShowingUpdate
        showHeldPromptAfterCall()
    }

    /// Skipped, postponed or installed: nothing is left to bring forward.
    func standardUserDriverWillFinishUpdateSession() {
        isHoldingPrompt = false
    }
}
#endif
