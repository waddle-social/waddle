import AVFoundation
import LiveKit
import os
import WaddleKit

/// Waits for the camera's first usable frame and keeps any capture session
/// failure reported while we wait.
final class CallCameraStartMonitor {
    private let observedFailure = OSAllocatedUnfairLock<CallMediaIssue.Reason?>(initialState: nil)
    private var observers: [any NSObjectProtocol] = []

    private init(capturer: VideoCapturer) {
        guard let session = (capturer as? CameraCapturer)?.captureSession else { return }
        let failure = observedFailure
        let center = NotificationCenter.default
        observers.append(
            center.addObserver(forName: AVCaptureSession.runtimeErrorNotification, object: session, queue: nil) { note in
                guard let error = note.userInfo?[AVCaptureSessionErrorKey] as? NSError else { return }
                let reason = CallDeviceErrorMapper.reason(for: error)
                if reason != .failed { failure.withLock { $0 = reason } }
            }
        )
        #if os(iOS)
        observers.append(
            center.addObserver(forName: AVCaptureSession.wasInterruptedNotification, object: session, queue: nil) { note in
                guard let raw = note.userInfo?[AVCaptureSessionInterruptionReasonKey] as? NSNumber,
                      AVCaptureSession.InterruptionReason(rawValue: raw.intValue) == .videoDeviceInUseByAnotherClient
                else { return }
                failure.withLock { $0 = .inUse }
            }
        )
        #endif
    }

    deinit {
        observers.forEach(NotificationCenter.default.removeObserver)
    }

    /// LiveKit checks publish permission before starting capture, then
    /// waits for a frame. Interpret that wait's timeout like a resume.
    @MainActor
    static func publish(
        _ track: LocalVideoTrack, in room: Room, while isCurrent: () -> Bool
    ) async -> CallCaptureAttempt.Outcome {
        guard isCurrent() else { return .superseded }
        let monitor = Self(capturer: track.capturer)
        do {
            _ = try await room.localParticipant.publish(videoTrack: track)
            return .started
        } catch {
            let failure = monitor.failure(for: error, from: track.capturer)
            await stop(track)
            return failure
        }
    }

    /// A reused publication stays muted until the camera produces a frame.
    @MainActor
    static func resume(
        _ publication: LocalTrackPublication, while isCurrent: () -> Bool
    ) async -> CallCaptureAttempt.Outcome {
        guard isCurrent() else { return .superseded }
        guard let track = publication.track as? LocalVideoTrack else { return .failed(.failed) }
        (track.capturer.processor as? CallBackgroundProcessor)?.prepareToResume()
        let monitor = Self(capturer: track.capturer)
        let failure: CallCaptureAttempt.Outcome
        do {
            try await track.start()
            let outcome = await monitor.waitForFrame(from: track.capturer, while: isCurrent)
            if outcome == .started, isCurrent() {
                try await publication.unmute()
                return .started
            }
            failure = outcome == .started ? .superseded : outcome
        } catch {
            failure = monitor.failure(for: error, from: track.capturer)
        }
        await stop(track)
        return failure
    }

    @MainActor
    private func waitForFrame(from capturer: VideoCapturer, while isCurrent: () -> Bool) async -> CallCaptureAttempt.Outcome {
        // Match the SDK's first-frame deadline for a new publication.
        let deadline = ContinuousClock.now + .seconds(10)
        while isCurrent() {
            if capturer.dimensions != nil { return .started }
            if let failure = observedFailure.withLock({ $0 }) { return .failed(failure) }
            if ContinuousClock.now >= deadline { return firstFrameFailure(from: capturer) }
            do { try await Task.sleep(for: .milliseconds(50)) } catch { return .failed(.failed) }
        }
        return .superseded
    }

    static func stop(_ track: LocalVideoTrack) async {
        try? await track.stop()
        // A throw during start can leave a capturer started before the
        // track records its own state. Balance that partial start too.
        if track.capturer.captureState == .started { _ = try? await track.capturer.stopCapture() }
    }

    private func failure(for error: Error, from capturer: VideoCapturer) -> CallCaptureAttempt.Outcome {
        let reason = CallDeviceErrorMapper.reason(for: error)
        guard reason == .failed, let liveKit = error as? LiveKitError,
              liveKit.type == .timedOut || liveKit.type == .capturerDimensionsNotResolved
        else { return .failed(reason) }
        return firstFrameFailure(from: capturer)
    }

    private func firstFrameFailure(from capturer: VideoCapturer) -> CallCaptureAttempt.Outcome {
        if let reason = observedFailure.withLock({ $0 }) { return .failed(reason) }
        let processor = capturer.processor as? CallBackgroundProcessor
        return processor?.isHoldingBackFirstFrame == true ? .backgroundFailed : .failed(.failed)
    }
}
