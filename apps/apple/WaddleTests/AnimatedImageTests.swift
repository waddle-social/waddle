#if os(macOS)
import AppKit
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Waddle

@MainActor
final class AnimatedImageDecoderTests: XCTestCase {
    func testFourSecondGIFKeepsAllOneHundredFrames() async throws {
        let size = CGSize(width: 480, height: 360)
        let gif = try encodedPicture(.gif, size: size, delays: Array(repeating: 0.04, count: 100))
        let result = await AnimatedImageDecoder.decodeInBackground(gif, animated: true, maxPixelSize: 720)
        let animation = try XCTUnwrap(result?.animation)
        XCTAssertEqual(animation.count, 100)
        var count = 0
        while count < animation.count {
            let frames = await animation.batch(startingAt: count)
            guard !frames.isEmpty else { return XCTFail("Playback ended at frame \(count)") }
            for frame in frames {
                let image = try XCTUnwrap(frame.image)
                XCTAssertEqual(image.width, 480)
                XCTAssertEqual(image.height, 360)
                XCTAssertEqual(frame.delay, 0.04, accuracy: 0.001)
                count += 1
            }
        }
        XCTAssertEqual(count, 100)
    }

    func testLongGIFKeepsItsDurationWithinPixelAndFrameBudgets() async throws {
        let delays = (0..<301).map { $0.isMultiple(of: 2) ? 0.04 : 0.09 }
        let naturalSize = CGSize(width: 400, height: 280)
        let gif = try encodedPicture(.gif, size: naturalSize, delays: delays)
        let pixelLimits: [CGFloat] = [64, 320, .infinity]
        for limit in pixelLimits {
            let result = await AnimatedImageDecoder.decodeInBackground(gif, animated: true, maxPixelSize: limit)
            let decoded = try XCTUnwrap(result)
            let animation = try XCTUnwrap(decoded.animation)
            XCTAssertEqual(decoded.size, naturalSize)
            XCTAssertEqual(decoded.poster.width, Int(min(naturalSize.width, limit)))
            var duration = 0.0
            var index = 0
            var previousBytes = 0
            let posterBytes = decoded.poster.bytesPerRow * decoded.poster.height
            var displayedBytes = posterBytes
            while index < animation.count {
                let frames = await animation.batch(startingAt: index)
                guard !frames.isEmpty else { return XCTFail("Playback stopped before the end") }
                XCTAssertLessThanOrEqual(frames.count, 3)
                var batchBytes = 0
                for frame in frames {
                    let image = try XCTUnwrap(frame.image)
                    XCTAssertLessThanOrEqual(CGFloat(max(image.width, image.height)), limit)
                    batchBytes += image.bytesPerRow * image.height
                    XCTAssertEqual(frame.delay, delays[index], accuracy: 0.001)
                    duration += frame.delay
                    index += 1
                }
                XCTAssertLessThanOrEqual(posterBytes + displayedBytes + previousBytes + batchBytes, AnimatedImageDecoder.byteBudget)
                let last = try XCTUnwrap(frames.last?.image)
                displayedBytes = last.bytesPerRow * last.height
                previousBytes = batchBytes
            }
            XCTAssertEqual(index, delays.count)
            XCTAssertEqual(duration, delays.reduce(0, +), accuracy: 0.01)
        }
    }

    func testSingleFrameGIFAndPNGKeepTheirNaturalSizeWhenDownsampled() async throws {
        let naturalSize = CGSize(width: 400, height: 280)
        for format in [UTType.gif, .png] {
            let data = try encodedPicture(format, size: naturalSize, delays: [0.1])
            let result = await AnimatedImageDecoder.decodeInBackground(data, animated: true, maxPixelSize: 100)
            let decoded = try XCTUnwrap(result)
            XCTAssertNil(decoded.animation)
            XCTAssertEqual(decoded.size, naturalSize)
            XCTAssertEqual(decoded.poster.width, 100)
            XCTAssertEqual(decoded.poster.height, 70)
        }
    }

    func testReducedMotionAndCancelledWorkDoNotDecodePlaybackFrames() async throws {
        let gif = try encodedPicture(.gif, size: CGSize(width: 64, height: 48), delays: [0.04, 0.1])
        let still = await AnimatedImageDecoder.decodeInBackground(gif, animated: false, maxPixelSize: 64)
        XCTAssertNotNil(still?.poster)
        XCTAssertNil(still?.animation)
        let task = Task { await AnimatedImageDecoder.decodeInBackground(gif, animated: true, maxPixelSize: 64) }
        task.cancel()
        let result = await task.value
        XCTAssertNil(result)

        let image = await AnimatedImageDecoder.decodeInBackground(gif, animated: true, maxPixelSize: 64)
        let animation = try XCTUnwrap(image?.animation)
        let batch = Task { await animation.batch(startingAt: 0) }
        batch.cancel()
        let cancelled = await batch.value
        XCTAssertTrue(cancelled.isEmpty)
    }
}

@MainActor
final class AnimatedImagePlaybackTests: XCTestCase {
    func testPlaybackCrossesBatchBoundariesLoopsAndStopsOnReplacement() async throws {
        let gif = try encodedPicture(.gif, size: CGSize(width: 48, height: 32), delays: Array(repeating: 0.1, count: 7))
        let result = await AnimatedImageDecoder.decodeInBackground(gif, animated: true, maxPixelSize: 48)
        let image = try XCTUnwrap(result)
        let window = try makeWindow()
        defer { window.close() }
        let view = PassthroughImageView(frame: try XCTUnwrap(window.contentView).bounds)
        window.contentView?.addSubview(view)
        try await show(window)
        view.update(image: image, animates: true)
        let layer = try XCTUnwrap(view.layer?.sublayers?.first)

        // Observe actual layer changes. Allow more than one loop on a busy runner.
        var last: AnyObject? = image.poster
        var changes = 0
        let deadline = ContinuousClock.now + .seconds(5)
        while ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
            guard let picture = layer.contents as AnyObject?, picture !== last else { continue }
            last = picture
            if picture === image.poster {
                if changes >= 4 { break }
                changes = 0
            } else {
                changes += 1
            }
        }
        XCTAssertGreaterThanOrEqual(changes, 4)
        XCTAssertTrue(last === image.poster, "Playback did not wrap to the first frame")

        let replacement = await AnimatedImageDecoder.decodeInBackground(gif, animated: false, maxPixelSize: 24)
        let still = try XCTUnwrap(replacement)
        view.update(image: still, animates: false)
        try await Task.sleep(for: .milliseconds(250))
        XCTAssertTrue(layer.contents as AnyObject? === still.poster, "A cancelled loop overwrote its replacement")
    }

    func testPlaybackFollowsAnimationSettingAndWindowMembership() async throws {
        let image = try await decodedGIF()
        let window = try makeWindow()
        defer { window.close() }
        let content = try XCTUnwrap(window.contentView)
        let view = PassthroughImageView(frame: content.bounds)
        view.update(image: image, animates: true)
        XCTAssertFalse(view.isPlaying)
        content.addSubview(view)

        try await show(window)
        XCTAssertTrue(view.isPlaying)

        view.update(image: image, animates: false)
        XCTAssertFalse(view.isPlaying)
        view.update(image: image, animates: true)
        XCTAssertTrue(view.isPlaying)

        view.removeFromSuperview()
        XCTAssertFalse(view.isPlaying)
    }

    func testPlaybackStopsOutsideTheScrollClipAndResumesOnReturn() async throws {
        let image = try await decodedGIF()
        let window = try makeWindow()
        defer { window.close() }
        let content = try XCTUnwrap(window.contentView)
        let scroll = NSScrollView(frame: content.bounds)
        let document = NSView(frame: NSRect(x: 0, y: 0, width: 160, height: 640))
        scroll.documentView = document
        content.addSubview(scroll)
        let view = PassthroughImageView(frame: NSRect(x: 0, y: 0, width: 32, height: 32))
        document.addSubview(view)
        view.update(image: image, animates: true)
        scroll.contentView.setBoundsOrigin(.zero)

        try await show(window)
        XCTAssertTrue(view.isPlaying)

        scroll.contentView.setBoundsOrigin(NSPoint(x: 0, y: 320))
        XCTAssertFalse(view.isPlaying)
        scroll.contentView.setBoundsOrigin(.zero)
        XCTAssertTrue(view.isPlaying)
    }

    private func decodedGIF() async throws -> DecodedAnimatedImage {
        let gif = try encodedPicture(.gif, size: CGSize(width: 32, height: 32), delays: [0.1, 0.2])
        let result = await AnimatedImageDecoder.decodeInBackground(gif, animated: true, maxPixelSize: 32)
        return try XCTUnwrap(result)
    }

    private func makeWindow() throws -> NSWindow {
        guard let screen = NSScreen.main else { throw XCTSkip("Playback needs a screen to show a window on") }
        let window = NSWindow(
            contentRect: NSRect(x: screen.visibleFrame.midX - 80, y: screen.visibleFrame.midY - 80, width: 160, height: 160),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        return window
    }

    /// A locked or headless session never shows the window, and playback rightly stays off there.
    private func show(_ window: NSWindow) async throws {
        window.orderFrontRegardless()
        let deadline = ContinuousClock.now + .seconds(5)
        while !window.occlusionState.contains(.visible), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        guard window.isVisible, window.occlusionState.contains(.visible) else {
            throw XCTSkip("The window server did not show the test window")
        }
    }
}

func encodedPicture(_ format: UTType, size: CGSize, delays: [Double]) throws -> Data {
    let data = NSMutableData()
    let destination = try XCTUnwrap(CGImageDestinationCreateWithData(data, format.identifier as CFString, delays.count, nil))
    let context = try XCTUnwrap(CGContext(
        data: nil, width: Int(size.width), height: Int(size.height), bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
    ))
    for (index, delay) in delays.enumerated() {
        context.setFillColor(red: index.isMultiple(of: 2) ? 0.2 : 0.8, green: 0.3, blue: 0.5, alpha: 1)
        context.fill(CGRect(origin: .zero, size: size))
        let frame = try XCTUnwrap(context.makeImage())
        let properties = [kCGImagePropertyGIFDictionary: [kCGImagePropertyGIFDelayTime: delay]] as CFDictionary
        CGImageDestinationAddImage(destination, frame, format == .gif ? properties : nil)
    }
    XCTAssertTrue(CGImageDestinationFinalize(destination))
    return data as Data
}
#endif
