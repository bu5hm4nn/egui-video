import AVFoundation
import CoreVideo
import Foundation

// Two silent 12-second H.264 MP4s with identical coded rasters. The portrait case
// is deliberately rotated by track metadata, not pre-rotated in the pixel buffer.
func writeFixture(_ url: URL, portrait: Bool, bakeRotation: Bool = false) throws {
    let baked = portrait && bakeRotation
    // Keep enough of the legacy player's intrinsic-size picture visible after a 140-point scroll.
    let width = baked ? 360 : 640, height = baked ? 640 : 360, fps: Int32 = 15
    let writer = try AVAssetWriter(outputURL: url, fileType: .mp4)
    let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
        AVVideoCodecKey: AVVideoCodecType.h264,
        AVVideoWidthKey: width, AVVideoHeightKey: height,
        AVVideoColorPropertiesKey: [AVVideoColorPrimariesKey: AVVideoColorPrimaries_ITU_R_709_2,
                                    AVVideoTransferFunctionKey: AVVideoTransferFunction_ITU_R_709_2,
                                    AVVideoYCbCrMatrixKey: AVVideoYCbCrMatrix_ITU_R_709_2],
    ])
    if portrait && !baked {
        input.transform = CGAffineTransform(a: 0, b: 1, c: -1, d: 0, tx: CGFloat(height), ty: 0)
    }
    let adapter = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input,
        sourcePixelBufferAttributes: [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
                                      kCVPixelBufferWidthKey as String: width,
                                      kCVPixelBufferHeightKey as String: height])
    guard writer.canAdd(input) else { throw Failure("cannot configure H.264 fixture writer") }
    writer.add(input)
    guard writer.startWriting() else { throw writer.error ?? Failure("cannot start fixture writer") }
    writer.startSession(atSourceTime: .zero)
    defer { if writer.status == .writing { writer.cancelWriting() } }

    func frame(cyan: Bool) throws -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        guard let pool = adapter.pixelBufferPool,
              CVPixelBufferPoolCreatePixelBuffer(nil, pool, &buffer) == kCVReturnSuccess,
              let buffer else { throw Failure("cannot allocate fixture frame") }
        guard CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess else {
            throw Failure("cannot lock fixture frame")
        }
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        guard let base = CVPixelBufferGetBaseAddress(buffer) else { throw Failure("missing fixture buffer data") }
        let stride = CVPixelBufferGetBytesPerRow(buffer)
        let bytes = base.assumingMemoryBound(to: UInt8.self)
        for y in 0..<height {
            for x in 0..<width {
                let patch = abs(x - width / 2) < width / 8 && abs(y - height / 2) < height / 8
                let top = baked ? x >= width / 2 : y < height / 2
                let left = baked ? y < height / 2 : x < width / 2
                let (r, g, b): (UInt8, UInt8, UInt8) = if patch {
                    cyan ? (24, 223, 223) : (223, 24, 223)
                } else if top {
                    left ? (223, 24, 24) : (24, 223, 24)
                } else {
                    left ? (24, 24, 223) : (223, 223, 24)
                }
                let i = y * stride + x * 4
                bytes[i] = b; bytes[i + 1] = g; bytes[i + 2] = r; bytes[i + 3] = 255
            }
        }
        return buffer
    }

    let first = try frame(cyan: false), second = try frame(cyan: true)
    let deadline = uptime() + 15
    for n in 0..<(12 * fps) {
        while !input.isReadyForMoreMediaData {
            try checkCancelled()
            guard uptime() < deadline, writer.status == .writing else {
                throw writer.error ?? Failure("fixture encoder did not become ready")
            }
            Thread.sleep(forTimeInterval: 0.005)
        }
        guard adapter.append(n < 3 * fps ? first : second, withPresentationTime: CMTime(value: Int64(n), timescale: fps)) else {
            throw writer.error ?? Failure("could not append fixture frame \(n)")
        }
    }
    writer.endSession(atSourceTime: CMTime(value: 12, timescale: 1))
    input.markAsFinished()
    let done = DispatchSemaphore(value: 0)
    writer.finishWriting { done.signal() }
    guard done.wait(timeout: .now() + 10) == .success, writer.status == .completed else {
        throw writer.error ?? Failure("fixture encoder did not finish")
    }
}

// Headless check of the encoded fixture and CGImage-to-raster path; this does
// not stand in for the real eframe/ScreenCaptureKit test.
func fixtureSelfTest(_ work: URL) throws {
    for (portrait, baked) in [(false, false), (true, false), (true, true)] {
        let url = work.appendingPathComponent("self-test-\(portrait)-\(baked).mp4")
        try writeFixture(url, portrait: portrait, bakeRotation: baked)
        let generator = AVAssetImageGenerator(asset: AVURLAsset(url: url))
        generator.appliesPreferredTrackTransform = true
        generator.requestedTimeToleranceBefore = .zero
        generator.requestedTimeToleranceAfter = .zero
        defer { generator.cancelAllCGImageGeneration() }
        for (seconds, phase): (Int64, Ink) in [(1, .magenta), (4, .cyan)] {
            let image: CGImage = try boundedResult("decode synthetic fixture") { completion in
                generator.generateCGImageAsynchronously(for: CMTime(value: seconds, timescale: 1)) { image, _, error in
                    completion(image, error)
                }
            }
            _ = try picture(Raster(image), portrait: portrait, phase: phase)
        }
    }
    print("PASS H.264 fixture self-test (landscape and portrait with track transform or baked rotation; both phases)")
}
