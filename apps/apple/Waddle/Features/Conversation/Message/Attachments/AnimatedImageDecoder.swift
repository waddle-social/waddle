import Foundation
import ImageIO
import WaddleKit
#if os(iOS)
import UIKit
#endif

/// Images prepared for playback without decoding on the main actor.
struct DecodedAnimatedImage: @unchecked Sendable {
    #if os(iOS)
    let image: UIImage
    #elseif os(macOS)
    let frames: [CGImage]
    let delays: [Double]

    var duration: Double { delays.reduce(0, +) }
    #endif
    /// The aspect ratio and unconstrained size used for layout.
    let size: CGSize
}

/// Downsamples image frames and drops them evenly to fit the playback budget
/// while preserving the loop length.
enum AnimatedImageDecoder {
    /// Twice the timeline's media width, in pixels.
    static let defaultMaxPixelSize: CGFloat = 720
    static let frameLimit = 200
    static let byteBudget = 16 * 1024 * 1024

    /// Decodes off the main actor.
    static func decodeInBackground(_ data: Data, animated: Bool, maxPixelSize: CGFloat) async -> DecodedAnimatedImage? {
        await Task.detached(priority: .userInitiated) {
            AnimatedImageDecoder.decode(data, animated: animated, maxPixelSize: maxPixelSize)
        }.value
    }

    /// An infinite pixel limit requests source resolution within the playback budget.
    static func decode(_ data: Data, animated: Bool, maxPixelSize: CGFloat) -> DecodedAnimatedImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
        let count = CGImageSourceGetCount(source)
        guard count > 0 else { return nil }
        let size = naturalSize(source)
        let plays = animated && count > 1
        var limit = maxPixelSize
        let frameByteLimit = byteBudget / 2
        if plays, let size {
            // Reserve space for two frames before decoding a full-resolution source.
            let estimatedBytes = size.width * size.height * 4
            if estimatedBytes > CGFloat(frameByteLimit) {
                let scale = sqrt(CGFloat(frameByteLimit) / estimatedBytes)
                limit = min(limit, max(1, floor(max(size.width, size.height) * scale)))
            }
        }

        guard var first = frame(source, at: 0, maxPixelSize: limit) else { return nil }
        guard plays else { return decoded([first], delays: [], naturalSize: size) }

        // Row padding and higher bit depths can exceed the size estimate.
        while pixelBytes(first) > frameByteLimit {
            let longest = max(first.width, first.height)
            guard longest > 1 else { return nil }
            let scale = sqrt(CGFloat(frameByteLimit) / CGFloat(pixelBytes(first)))
            limit = max(1, min(CGFloat(longest - 1), floor(CGFloat(longest) * scale)))
            guard let smaller = frame(source, at: 0, maxPixelSize: limit),
                  max(smaller.width, smaller.height) < longest else { return nil }
            first = smaller
        }

        let maxFrames = min(frameLimit, byteBudget / max(pixelBytes(first), 1))
        var step = AnimationFrameTiming.step(frameCount: count, maxFrames: maxFrames)
        while true {
            if let frames = sampledFrames(source, first: first, count: count, step: step, maxPixelSize: limit) {
                let delays = (0..<count).map { AnimationFrameTiming.normalized(delay(source, at: $0)) }
                let merged = AnimationFrameTiming.mergedDelays(delays, step: step)
                return decoded(frames, delays: merged, naturalSize: size)
            }
            // Frames can have different row strides. Keep them evenly spaced on retry.
            step = min(count, step * 2)
        }
    }

    private static func sampledFrames(
        _ source: CGImageSource, first: CGImage, count: Int, step: Int, maxPixelSize: CGFloat
    ) -> [CGImage]? {
        var frames = [first]
        var remaining = byteBudget - pixelBytes(first)
        for index in stride(from: step, to: count, by: step) {
            // Repeat the previous image when a damaged frame cannot be decoded.
            let next = frame(source, at: index, maxPixelSize: maxPixelSize) ?? frames[frames.count - 1]
            let bytes = pixelBytes(next)
            guard bytes <= remaining else { return nil }
            frames.append(next)
            remaining -= bytes
        }
        return frames
    }

    private static func pixelBytes(_ image: CGImage) -> Int {
        image.bytesPerRow * image.height
    }

    private static func decoded(_ frames: [CGImage], delays: [Double], naturalSize: CGSize?) -> DecodedAnimatedImage {
        let first = frames[0]
        #if os(iOS)
        let still = UIImage(cgImage: first)
        let playback = AnimationFrameTiming.playback(delays)
        var slots: [UIImage] = []
        var previousFrame = first
        var previousImage = still
        for (frame, repeats) in zip(frames, playback.repeats) {
            if frame !== previousFrame {
                previousFrame = frame
                previousImage = UIImage(cgImage: frame)
            }
            slots.append(contentsOf: repeatElement(previousImage, count: repeats))
        }
        guard slots.count > 1, let animation = UIImage.animatedImage(with: slots, duration: playback.duration) else {
            return DecodedAnimatedImage(image: still, size: still.size)
        }
        return DecodedAnimatedImage(image: animation, size: still.size)
        #elseif os(macOS)
        return DecodedAnimatedImage(
            frames: frames,
            delays: frames.count > 1 ? delays : [],
            size: naturalSize ?? CGSize(width: first.width, height: first.height)
        )
        #endif
    }

    private static func naturalSize(_ source: CGImageSource) -> CGSize? {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = (properties[kCGImagePropertyPixelWidth] as? NSNumber)?.doubleValue, width > 0,
              let height = (properties[kCGImagePropertyPixelHeight] as? NSNumber)?.doubleValue, height > 0
        else { return nil }
        let orientation = (properties[kCGImagePropertyOrientation] as? NSNumber)?.intValue ?? 1
        // Match the orientation applied by the thumbnail transform.
        return (5...8).contains(orientation) ? CGSize(width: height, height: width) : CGSize(width: width, height: height)
    }

    /// One composited frame, downsampled to `maxPixelSize`.
    private static func frame(_ source: CGImageSource, at index: Int, maxPixelSize: CGFloat) -> CGImage? {
        var options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
        ]
        if maxPixelSize.isFinite {
            options[kCGImageSourceThumbnailMaxPixelSize] = maxPixelSize
        }
        return CGImageSourceCreateThumbnailAtIndex(source, index, options as CFDictionary)
    }

    /// The frame's declared delay: GIF, WebP or APNG, unclamped first.
    private static func delay(_ source: CGImageSource, at index: Int) -> Double? {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any] else {
            return nil
        }
        let formats: [(dictionary: CFString, unclamped: CFString, clamped: CFString)] = [
            (kCGImagePropertyGIFDictionary, kCGImagePropertyGIFUnclampedDelayTime, kCGImagePropertyGIFDelayTime),
            (kCGImagePropertyWebPDictionary, kCGImagePropertyWebPUnclampedDelayTime, kCGImagePropertyWebPDelayTime),
            (kCGImagePropertyPNGDictionary, kCGImagePropertyAPNGUnclampedDelayTime, kCGImagePropertyAPNGDelayTime),
        ]
        for format in formats {
            guard let values = properties[format.dictionary] as? [CFString: Any] else { continue }
            if let unclamped = (values[format.unclamped] as? NSNumber)?.doubleValue, unclamped > 0 {
                return unclamped
            }
            return (values[format.clamped] as? NSNumber)?.doubleValue
        }
        return nil
    }
}
