import CoreGraphics
import Foundation

struct Failure: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}

// RGB channel masks after normalization to sRGB. Classify chroma rather than
// depending on exact RGB values across H.264, display color spaces and renderers.
enum Ink: Int { case red = 1, green, yellow, blue, magenta, cyan }

struct Bounds: CustomStringConvertible {
    let left, top, right, bottom: Int
    var width: Int { right - left + 1 }
    var height: Int { bottom - top + 1 }
    var description: String { "\(width)x\(height) at (\(left),\(top))" }
}

struct Raster {
    let width, height: Int
    let bytes: [UInt8]  // RGBX, top row first

    init(width: Int, height: Int, bytes: [UInt8]) {
        self.width = width
        self.height = height
        self.bytes = bytes
    }

    init(_ image: CGImage) throws {
        let w = image.width, h = image.height
        guard (100...4096).contains(w), (100...4096).contains(h) else {
            throw Failure("unexpected window capture size \(w)x\(h)")
        }
        var bytes = [UInt8](repeating: 0, count: w * h * 4)
        try bytes.withUnsafeMutableBytes { raw in
            guard let context = CGContext(data: raw.baseAddress, width: w, height: h,
                                          bitsPerComponent: 8, bytesPerRow: w * 4,
                                          space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                          bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue |
                                                      CGBitmapInfo.byteOrder32Big.rawValue) else {
                throw Failure("could not normalize capture to sRGB")
            }
            context.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
        }
        self.init(width: w, height: h, bytes: bytes)
    }

    func ink(_ x: Int, _ y: Int) -> Ink? {
        let i = (y * width + x) * 4
        let r = Int(bytes[i]), g = Int(bytes[i + 1]), b = Int(bytes[i + 2])
        let high = max(r, g, b), low = min(r, g, b)
        guard high > 100, high - low > 65 else { return nil }
        let mid = (high + low) / 2
        return Ink(rawValue: (r > mid ? 1 : 0) | (g > mid ? 2 : 0) | (b > mid ? 4 : 0))
    }

    func videoBounds() throws -> Bounds {
        // Ignore occasional colored pixels (e.g. window decorations); video has
        // broad, saturated rows and columns. Still count large spills in the bounds.
        var rows = [Int](repeating: 0, count: height)
        var cols = [Int](repeating: 0, count: width)
        for y in stride(from: 0, to: height, by: 2) {
            for x in stride(from: 0, to: width, by: 2) where ink(x, y) != nil {
                rows[y] += 1
                cols[x] += 1
            }
        }
        guard let top = rows.firstIndex(where: { $0 >= 35 }),
              let bottom = rows.lastIndex(where: { $0 >= 35 }),
              let left = cols.firstIndex(where: { $0 >= 35 }),
              let right = cols.lastIndex(where: { $0 >= 35 }),
              right - left >= 90, bottom - top >= 75 else {
            throw Failure("no large chromatic video rectangle")
        }
        return Bounds(left: left, top: top, right: right, bottom: bottom)
    }

    func sample(_ bounds: Bounds, _ fx: Double, _ fy: Double, _ expected: Ink) throws {
        let cx = bounds.left + Int(Double(bounds.width) * fx)
        let cy = bounds.top + Int(Double(bounds.height) * fy)
        var matching = 0
        for y in (cy - 3)...(cy + 3) {
            for x in (cx - 3)...(cx + 3) where ink(x, y) == expected { matching += 1 }
        }
        guard matching >= 42 else {
            throw Failure("expected \(expected) at (\(cx),\(cy)), saw \(String(describing: ink(cx, cy))) (\(matching)/49 matches)")
        }
    }
}

func picture(_ raster: Raster, portrait: Bool, phase: Ink) throws -> Bounds {
    let b = try raster.videoBounds()
    let target = portrait ? 9.0 / 16.0 : 16.0 / 9.0
    guard abs(Double(b.width) / Double(b.height) / target - 1) < 0.04 else {
        throw Failure("video bounds \(b) are not within 4% of aspect \(target)")
    }
    let corners: [Ink] = portrait ? [.blue, .red, .yellow, .green] : [.red, .green, .blue, .yellow]
    try raster.sample(b, 0.2, 0.2, corners[0])
    try raster.sample(b, 0.8, 0.2, corners[1])
    try raster.sample(b, 0.2, 0.8, corners[2])
    try raster.sample(b, 0.8, 0.8, corners[3])
    try raster.sample(b, 0.5, 0.5, phase)
    return b
}

func clipping(before: Raster, bounds b: Bounds, after: Raster, shift: Int) throws {
    let a = try after.videoBounds()
    let tolerance = 10 // capture is requested in window points; allow clip margin and rounding
    guard before.width == after.width, before.height == after.height,
          abs(a.left - b.left) <= tolerance, abs(a.right - b.right) <= tolerance,
          abs(a.top - b.top) <= tolerance, abs(a.bottom - (b.bottom - shift)) <= tolerance,
          b.height - a.height >= shift - 2 * tolerance else {
        throw Failure("scroll \(shift): expected top crop, bounds changed from \(b) to \(a)")
    }
    var matches = 0, samples = 0
    for y in stride(from: a.top + 12, to: a.bottom - 12, by: 9) {
        for x in stride(from: a.left + 12, to: a.right - 12, by: 9) {
            samples += 1
            if y + shift < before.height, let previous = before.ink(x, y + shift),
               after.ink(x, y) == previous { matches += 1 }
        }
    }
    guard samples > 50, matches * 100 >= samples * 92 else {
        throw Failure("retained scroll crop does not match shifted video (\(matches)/\(samples) samples)")
    }
}
