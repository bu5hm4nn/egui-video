import CoreMedia
import CoreVideo
import Foundation
import ScreenCaptureKit

// See cadence-fixture.md. Locate the fixture's gray raster before sampling marker
// cells: window chrome and the player's black letterbox are not video coordinates.
private func ordinal(_ image: CVPixelBuffer) -> Int? {
    guard CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA,
          CVPixelBufferLockBaseAddress(image, .readOnly) == kCVReturnSuccess else { return nil }
    defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
    guard let base = CVPixelBufferGetBaseAddress(image) else { return nil }
    let width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image)
    let stride = CVPixelBufferGetBytesPerRow(image), pixels = base.assumingMemoryBound(to: UInt8.self)
    guard width >= 100, height >= 80, stride >= width * 4 else { return nil }
    var rows = [Int](repeating: 0, count: height)
    var cols = [Int](repeating: 0, count: width)
    for y in strideByTwo(height) {
        for x in strideByTwo(width) {
            let i = y * stride + x * 4
            let g = Int(pixels[i + 1])
            if (65...130).contains(g), abs(Int(pixels[i]) - g) <= 8, abs(Int(pixels[i + 2]) - g) <= 8 {
                rows[y] += 1
                cols[x] += 1
            }
        }
    }
    guard let top = rows.firstIndex(where: { $0 >= width / 6 }),
          let bottom = rows.lastIndex(where: { $0 >= width / 6 }),
          let left = cols.firstIndex(where: { $0 >= height / 6 }),
          let right = cols.lastIndex(where: { $0 >= height / 6 }),
          right - left > width / 2, bottom - top > height / 2 else { return nil }
    let w = right - left + 1, h = bottom - top + 1
    var bits: [Int] = []
    for row in 0..<3 {
        for col in 0..<8 {
            let u = 76 + 24 * col, v = 48 + 22 * row
            let samples = [(0, 0), (-3, 0), (3, 0), (0, -3), (0, 3)].map { dx, dy in
                Int(pixels[(top + (v + dy) * h / 180) * stride + (left + (u + dx) * w / 320) * 4 + 1])
            }
            let green = samples.sorted()[2]
            if green <= 64 { bits.append(0) }
            else if green >= 192 { bits.append(1) }
            else { return nil }
        }
    }
    return decodeMarker(bits)
}

private func strideByTwo(_ end: Int) -> StrideTo<Int> { stride(from: 0, to: end, by: 2) }

private func decodeMarker(_ bits: [Int]) -> Int? {
    guard Array(bits[0..<8]) == [1, 1, 0, 1, 0, 0, 1, 0],
          Array(bits[19..<24]) == [0, 0, 1, 0, 1],
          bits[8...18].reduce(0, ^) == 0 else { return nil }
    let id = bits[8..<18].enumerated().reduce(0) { $0 | ($1.element << $1.offset) }
    return id < 840 ? id : nil
}

func cadenceMarkerSelfTest() throws {
    func marker(_ id: Int) -> [Int] {
        let bits = (0..<10).map { (id >> $0) & 1 }
        return [1, 1, 0, 1, 0, 0, 1, 0] + bits + [bits.reduce(0, ^), 0, 0, 1, 0, 1]
    }
    for id in 0..<840 {
        let bits = marker(id)
        guard decodeMarker(bits) == id else { throw Failure("bad cadence marker \(id)") }
        for bit in bits.indices {
            var corrupt = bits
            corrupt[bit] ^= 1
            guard decodeMarker(corrupt) == nil else { throw Failure("accepted corrupt marker \(id)") }
        }
    }
    guard decodeMarker(marker(840)) == nil else { throw Failure("accepted out-of-range cadence marker") }
}

private final class CadenceOutput: NSObject, SCStreamOutput {
    private let lock = NSLock()
    private var samples: [(Double, Int?)] = []

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, sample.isValid,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let status = attachments.first?[.status] as? Int,
              status == SCFrameStatus.complete.rawValue,
              let image = sample.imageBuffer else { return }
        let time = sample.presentationTimeStamp.seconds
        guard time.isFinite else { return }
        let id = ordinal(image)
        lock.lock()
        defer { lock.unlock() }
        guard samples.count < 2048, samples.last.map({ time > $0.0 }) ?? true else { return }
        samples.append((time, id))
    }

    func report(_ label: String) throws {
        lock.lock()
        defer { lock.unlock() }
        let decoded = samples.compactMap { time, id in id.map { (time, $0) } }
        let invalid = samples.count - decoded.count
        guard let first = decoded.first, let last = decoded.last, last.0 - first.0 >= 5,
              invalid * 20 <= samples.count else {
            throw Failure("insufficient readable cadence markers: \(label), decoded=\(decoded.count), invalid=\(invalid)")
        }
        var previous = first
        var repeats = 0, unseen = 0
        var gaps: [Double] = []
        for sample in decoded.dropFirst() {
            let delta = sample.1 - previous.1
            guard delta >= 0 else { throw Failure("cadence ordinal moved backward: \(previous.1) -> \(sample.1)") }
            if delta == 0 { repeats += 1; continue }
            unseen += delta - 1
            gaps.append((sample.0 - previous.0) * 1000)
            previous = sample
        }
        let span = last.0 - first.0
        let advance = Double(last.1 - first.1) / span
        guard (57...63).contains(advance), !gaps.isEmpty else {
            throw Failure("cadence ordinal did not advance at real time: \(advance) IDs/s")
        }
        gaps.sort()
        let p95 = gaps[Int(ceil(Double(gaps.count) * 0.95)) - 1]
        print(String(format: "CADENCE %@ span=%.2fs captures=%d invalid=%d ids=%d...%d unique=%d observed_hz=%.1f repeats=%d unobserved=%d gap_p95_ms=%.1f max_ms=%.1f",
                     label, span, samples.count, invalid, first.1, last.1, gaps.count + 1,
                     Double(gaps.count) / span, repeats, unseen, p95, gaps.last!))
    }
}

func measureCadence(filter: SCContentFilter, label: String, check: () throws -> Void) throws {
    let config = SCStreamConfiguration()
    config.width = 320
    config.height = Int((320 * filter.contentRect.height / filter.contentRect.width).rounded())
    config.pixelFormat = kCVPixelFormatType_32BGRA
    config.minimumFrameInterval = CMTime(value: 1, timescale: 60)
    config.queueDepth = 3
    config.showsCursor = false
    config.includeChildWindows = false
    config.capturesAudio = false
    let stream = SCStream(filter: filter, configuration: config, delegate: nil)
    let output = CadenceOutput()
    try stream.addStreamOutput(output, type: .screen, sampleHandlerQueue: DispatchQueue(label: "video03.cadence"))
    defer { try? stream.removeStreamOutput(output, type: .screen) }
    let _: Bool = try boundedResult("start window stream") { done in
        stream.startCapture { done(true, $0) }
    }
    var stopped = false
    defer { if !stopped { stream.stopCapture { _ in } } }
    let deadline = uptime() + 8
    repeat {
        try check()
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
    } while uptime() < deadline
    let _: Bool = try boundedResult("stop window stream") { done in
        stream.stopCapture { done(true, $0) }
    }
    stopped = true
    try output.report(label)
}
