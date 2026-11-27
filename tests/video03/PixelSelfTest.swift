import Foundation

func pixelSelfTest() throws {
    // Independent, uncompressed stand-ins for captured windows. The real fixtures use
    // a different (320x180) raster and AVFoundation, not this drawing code.
    func raster(portrait: Bool = false, swapped: Bool = false, stretched: Bool = false,
                cyan: Bool = false, scroll: Int = 0, clipped: Bool = true) -> Raster {
        let w = 460, h = 340
        let vw = portrait ? 126 : 224, vh = stretched ? 160 : (portrait ? 224 : 126)
        var bytes = [UInt8](repeating: 25, count: w * h * 4)
        for y in 0..<vh {
            for x in 0..<vw {
                let sy = 30 + y - scroll
                if sy < (clipped ? 30 : 0) { continue }
                let i = (sy * w + 80 + x) * 4
                var rgb = if portrait {
                    y < vh / 2 ? (x < vw / 2 ? [25, 35, 210] : [215, 20, 35])
                               : (x < vw / 2 ? [200, 210, 35] : [25, 205, 45])
                } else {
                    y < vh / 2 ? ((x < vw / 2) != swapped ? [215, 20, 35] : [25, 205, 45])
                               : (x < vw / 2 ? [25, 35, 210] : [200, 210, 35])
                }
                if abs(x - vw / 2) < vw / 8 && abs(y - vh / 2) < vh / 8 {
                    rgb = cyan ? [20, 215, 200] : [210, 20, 220]
                }
                for c in 0..<3 { bytes[i + c] = UInt8(rgb[c]) }
            }
        }
        return Raster(width: w, height: h, bytes: bytes)
    }
    func rejects(_ label: String, _ check: () throws -> Void) throws {
        do { try check() } catch { return }
        throw Failure("self-test accepted \(label)")
    }
    let landscape = raster()
    let bounds = try picture(landscape, portrait: false, phase: .magenta)
    _ = try picture(raster(portrait: true), portrait: true, phase: .magenta)
    _ = try picture(raster(cyan: true), portrait: false, phase: .cyan)
    try rejects("wrong orientation") { _ = try picture(raster(swapped: true), portrait: false, phase: .magenta) }
    try rejects("wrong aspect") { _ = try picture(raster(stretched: true), portrait: false, phase: .magenta) }
    try rejects("stale phase") { _ = try picture(raster(cyan: true), portrait: false, phase: .magenta) }
    try clipping(before: landscape, bounds: bounds, after: raster(scroll: 40), shift: 40)
    try rejects("unclipped spill") {
        try clipping(before: landscape, bounds: bounds, after: raster(scroll: 40, clipped: false), shift: 40)
    }
    try rejects("unmoved image") { try clipping(before: landscape, bounds: bounds, after: landscape, shift: 40) }
    print("PASS pixel oracle self-test (including orientation, aspect, phase and clipping mutations)")
}
