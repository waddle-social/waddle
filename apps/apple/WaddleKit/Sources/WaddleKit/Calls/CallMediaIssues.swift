/// Something of ours a call could not use (web `call-media-issues`): the
/// microphone, the camera or the screen. Shown as a notice that can be
/// checked again or put away, never as an error: the call goes on.
public struct CallMediaIssue: Equatable, Identifiable, Sendable {
    public enum Kind: String, CaseIterable, Hashable, Sendable {
        case microphone, camera, screen
        /// The blur behind us in the camera's picture.
        case background
    }

    public enum Reason: Equatable, Sendable {
        /// The person has not allowed Waddle the device.
        case denied
        /// No device of this kind is available.
        case missing
        /// Another app is using the device.
        case inUse
        /// The start failed or timed out.
        case failed
    }

    public let kind: Kind
    public let reason: Reason

    public var id: Kind { kind }

    public init(kind: Kind, reason: Reason) {
        self.kind = kind
        self.reason = reason
    }

    /// Where the person changes what Waddle may use, which decides what they can be told to do.
    public enum Platform: Equatable, Sendable {
        /// System Settings; a change may take a relaunch to be seen.
        case mac
        /// Settings; the system closes the app when a privacy switch changes, so the call ends.
        case phone

        public static var current: Self {
            #if os(macOS)
            .mac
            #else
            .phone
            #endif
        }
    }

    /// What happened, what it meant for the call, and what to do about it.
    public func message(on platform: Platform = .current) -> String {
        switch (kind, reason) {
        case (.microphone, .denied): "Waddle is not allowed to use the microphone, so nobody hears you. \(Self.remedy(on: platform))"
        case (.microphone, .missing), (.camera, .missing): "No \(deviceName) detected. Connect one, then check again."
        case (.microphone, .inUse), (.camera, .inUse): "Your \(deviceName) is in use by another app. Close it, then check again."
        case (.microphone, .failed): "Couldn't start your microphone — you joined as a listener."
        case (.camera, .denied): "Waddle is not allowed to use the camera, so nobody sees you. \(Self.remedy(on: platform))"
        case (.camera, .failed): "Couldn't start your camera — you joined without video."
        case (.screen, .denied):
            "Waddle cannot share the screen until you allow it under Screen & System Audio Recording in System Settings and reopen Waddle."
        case (.screen, .failed), (.screen, .missing), (.screen, .inUse): "That could not be shared. Try again."
        case (.background, _):
            "Your background could not be blurred, so your camera's picture is being held back. Check again, or turn the blur off in call settings."
        }
    }

    private static func remedy(on platform: Platform) -> String {
        switch platform {
        case .mac: "Allow it in System Settings, then check again; Waddle may need reopening first."
        case .phone: "Allow it in Settings. The system closes Waddle when you do, so you will need to join again."
        }
    }

    /// The same in a line, for a surface with no buttons: the dock and the sidebar's card.
    public var line: String {
        switch (kind, reason) {
        case (.microphone, .denied): "Waddle is not allowed to use the microphone. Change that in Settings."
        case (.microphone, .missing), (.camera, .missing): "No \(deviceName) detected."
        case (.microphone, .inUse), (.camera, .inUse): "Your \(deviceName) is in use by another app."
        case (.microphone, .failed), (.camera, .failed): "Couldn't start your \(deviceName)."
        case (.camera, .denied): "Waddle is not allowed to use the camera. Change that in Settings."
        case (.screen, .denied): "Waddle is not allowed to record the screen. Change that in System Settings."
        case (.screen, .failed), (.screen, .missing), (.screen, .inUse): "That could not be shared. Try again."
        case (.background, _): "Your background could not be blurred, so your camera's picture is held back."
        }
    }

    /// What the device is called in a button's spoken name.
    public var deviceName: String {
        switch kind {
        case .microphone: "microphone"
        case .camera: "camera"
        case .screen: "screen"
        case .background: "background blur"
        }
    }

    /// The button that tries again: for a device, checking whether it may
    /// be used now and turning it on if so; for the screen, picking again.
    public var retryTitle: String {
        kind == .screen ? "Share again" : "Check again"
    }

    /// Refused in the system's settings, which is where it is put right.
    public var opensSettings: Bool { reason == .denied }
}

public enum CallMediaIssues {
    /// What a call's media reports about our own devices.
    public struct Report: Equatable, Sendable {
        public var microphoneIssue: CallMediaIssue.Reason?
        public var cameraIssue: CallMediaIssue.Reason?
        public var isScreenBlocked = false
        public var didScreenShareFail = false
        /// The blur is on and is not producing a picture, so nothing of the camera is sent.
        public var isBackgroundFailing = false
        /// How many failures each kind of media has reported in this call.
        public var failureCounts: [CallMediaIssue.Kind: Int] = [:]

        public init(
            microphoneIssue: CallMediaIssue.Reason? = nil, cameraIssue: CallMediaIssue.Reason? = nil, isScreenBlocked: Bool = false,
            didScreenShareFail: Bool = false, isBackgroundFailing: Bool = false,
            failureCounts: [CallMediaIssue.Kind: Int] = [:]
        ) {
            self.microphoneIssue = microphoneIssue
            self.cameraIssue = cameraIssue
            self.isScreenBlocked = isScreenBlocked
            self.didScreenShareFail = didScreenShareFail
            self.isBackgroundFailing = isBackgroundFailing
            self.failureCounts = failureCounts
        }
    }

    /// The notices a person has put away, each with how often its device
    /// had failed by then. One more failure, from the stage, the dock
    /// or the sidebar's card alike, is news, and the notice is back.
    public struct Dismissals: Equatable, Sendable {
        private var failureCountsWhenDismissed: [CallMediaIssue.Kind: Int] = [:]

        public init() { /* Nothing put away. */ }

        public mutating func dismiss(_ kind: CallMediaIssue.Kind, in report: Report) {
            failureCountsWhenDismissed[kind] = report.failureCounts[kind] ?? 0
        }

        public func hides(_ kind: CallMediaIssue.Kind, in report: Report) -> Bool {
            failureCountsWhenDismissed[kind].map { $0 >= report.failureCounts[kind] ?? 0 } ?? false
        }
    }

    /// The notices to show, the microphone's first: without it nobody
    /// hears us. One the person put away for this call is left out.
    public static func shown(for report: Report, dismissed: Dismissals = Dismissals()) -> [CallMediaIssue] {
        var issues: [CallMediaIssue] = []
        if let reason = report.microphoneIssue { issues.append(CallMediaIssue(kind: .microphone, reason: reason)) }
        if let reason = report.cameraIssue { issues.append(CallMediaIssue(kind: .camera, reason: reason)) }
        if report.isScreenBlocked {
            issues.append(CallMediaIssue(kind: .screen, reason: .denied))
        } else if report.didScreenShareFail {
            issues.append(CallMediaIssue(kind: .screen, reason: .failed))
        }
        if report.isBackgroundFailing { issues.append(CallMediaIssue(kind: .background, reason: .failed)) }
        return issues.filter { !dismissed.hides($0.kind, in: report) }
    }

    /// One line for a surface with no room for a list, as the dock and the
    /// sidebar's card: the first notice's words.
    public static func line(for report: Report) -> String? {
        shown(for: report).first?.line
    }
}
