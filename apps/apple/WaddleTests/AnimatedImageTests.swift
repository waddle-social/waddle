#if os(macOS)
import AppKit
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Waddle

final class AnimatedImageDecoderTests: XCTestCase {
    func testLongGIFKeepsItsDurationWithinPixelAndFrameBudgets() throws {
        let delays = (0..<301).map { $0.isMultiple(of: 2) ? 0.04 : 0.09 }
        let naturalSize = CGSize(width: 400, height: 280)
        let gif = try encodedPicture(.gif, size: naturalSize, delays: delays)

        // Small frames exercise the count limit; larger ones exercise the byte limit.
        let pixelLimits: [CGFloat] = [64, 320, .infinity]
        for maxPixelSize in pixelLimits {
            let decoded = try XCTUnwrap(AnimatedImageDecoder.decode(gif, animated: true, maxPixelSize: maxPixelSize))

            XCTAssertGreaterThan(decoded.frames.count, 1)
            XCTAssertLessThanOrEqual(decoded.frames.count, AnimatedImageDecoder.frameLimit)
            XCTAssertLessThanOrEqual(
                decoded.frames.reduce(0) { $0 + $1.bytesPerRow * $1.height }, AnimatedImageDecoder.byteBudget
            )
            XCTAssertTrue(decoded.frames.allSatisfy { CGFloat(max($0.width, $0.height)) <= maxPixelSize })
            XCTAssertEqual(decoded.frames.first?.width, Int(min(naturalSize.width, maxPixelSize)))
            XCTAssertEqual(decoded.duration, delays.reduce(0, +), accuracy: 0.01)
            XCTAssertEqual(decoded.size, naturalSize)
        }
    }

    func testSingleFrameGIFAndPNGKeepTheirNaturalSizeWhenDownsampled() throws {
        let naturalSize = CGSize(width: 400, height: 280)
        for format in [UTType.gif, .png] {
            let data = try encodedPicture(format, size: naturalSize, delays: [0.1])
            let decoded = try XCTUnwrap(AnimatedImageDecoder.decode(data, animated: true, maxPixelSize: 100))

            XCTAssertEqual(decoded.frames.count, 1)
            XCTAssertEqual(decoded.duration, 0)
            XCTAssertEqual(decoded.size, naturalSize)
            XCTAssertEqual(decoded.frames.first?.width, 100)
            XCTAssertEqual(decoded.frames.first?.height, 70)
        }
    }
}

@MainActor
final class AnimatedImagePlaybackTests: XCTestCase {
    func testPlaybackFollowsAnimationSettingAndWindowMembership() async throws {
        let image = try decodedGIF()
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
        let image = try decodedGIF()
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

    private func decodedGIF() throws -> DecodedAnimatedImage {
        let gif = try encodedPicture(.gif, size: CGSize(width: 32, height: 32), delays: [0.1, 0.2])
        return try XCTUnwrap(AnimatedImageDecoder.decode(gif, animated: true, maxPixelSize: 32))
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

private func encodedPicture(_ format: UTType, size: CGSize, delays: [Double]) throws -> Data {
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
