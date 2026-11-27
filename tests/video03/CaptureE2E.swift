import CoreGraphics
import Foundation
import ScreenCaptureKit

private struct NotRun: Error { let reason: String }

func uptime() -> TimeInterval { ProcessInfo.processInfo.systemUptime }

private final class Interrupt {
    private let lock = NSLock()
    private var interrupted = false
    private var sources: [DispatchSourceSignal] = []

    func install() {
        for sig in [SIGINT, SIGTERM, SIGHUP] {
            signal(sig, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: sig, queue: .global())
            source.setEventHandler { [weak self] in
                guard let self else { return }
                self.lock.lock()
                self.interrupted = true
                self.lock.unlock()
            }
            sources.append(source)
            source.activate()
        }
    }

    func check() throws {
        lock.lock()
        defer { lock.unlock() }
        if interrupted { throw Failure("interrupted") }
    }
}

private let interrupt = Interrupt()
func checkCancelled() throws { try interrupt.check() }

private func preflight() throws {
    let session = CGSessionCopyCurrentDictionary() as? [String: Any]
    // The runtime login-done key differs from the spelling in some SDK headers.
    let loginDone = (session?["kCGSessionLoginDoneKey"] ?? session?["kCGSSessionLoginDoneKey"]) as? Bool
    guard session?["kCGSSessionOnConsoleKey"] as? Bool == true,
          loginDone == true,
          session?["kCGSSessionUserIDKey"] as? Int == Int(getuid()),
          session?["CGSSessionScreenIsLocked"] as? Bool != true else {
        throw NotRun(reason: "no unlocked, logged-in console GUI session for this user")
    }
    guard CGPreflightScreenCaptureAccess() else {
        throw NotRun(reason: "the invoking process has no existing Screen Recording consent")
    }
}

func boundedResult<T>(_ name: String, _ start: (@escaping (T?, Error?) -> Void) -> Void) throws -> T {
    let done = DispatchSemaphore(value: 0)
    var reply: Result<T, Error>?
    start { value, error in
        if let error { reply = .failure(error) }
        else if let value { reply = .success(value) }
        else { reply = .failure(Failure("\(name) returned no result")) }
        done.signal()
    }
    let deadline = uptime() + 5
    repeat {
        try checkCancelled()
        // Also allow callbacks that need the main run loop to make progress.
        if done.wait(timeout: .now()) == .success {
            do { return try reply!.get() }
            catch let error as NSError where error.domain == SCStreamErrorDomain && error.code == -3801 {
                throw NotRun(reason: "ScreenCaptureKit denied Screen Recording access")
            }
        }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.02))
    } while uptime() < deadline
    throw Failure("\(name) timed out")
}

private struct Status {
    let seq: Int
    let outcome, state: String
    let hasPosition, hasAspect: Bool

    init?(_ url: URL) {
        guard let line = try? String(contentsOf: url, encoding: .utf8) else { return nil }
        let fields = line.split(whereSeparator: \.isWhitespace)
        guard fields.count == 5, let seq = Int(fields[0]),
              let position = Bool(String(fields[3])), let aspect = Bool(String(fields[4])) else { return nil }
        self.seq = seq; outcome = String(fields[1]); state = String(fields[2])
        hasPosition = position; hasAspect = aspect
    }
}

private final class WindowRun {
    let process = Process()
    let dir: URL
    let title = "egui-video VIDEO-03 \(UUID().uuidString)"
    var windowID: CGWindowID?
    var seq = 0

    init(_ binary: URL, fixture: URL, dir: URL) throws {
        self.dir = dir
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        process.executableURL = binary
        process.arguments = [fixture.path]
        var env = ProcessInfo.processInfo.environment
        env["EGUI_VIDEO_SCREEN_E2E_DIR"] = dir.path
        env["EGUI_VIDEO_SCREEN_E2E_TITLE"] = title
        process.environment = env
        try process.run()
    }

    func close() {
        guard process.isRunning else { return }
        try? "\(seq + 1) quit\n".write(to: dir.appendingPathComponent("command"), atomically: true, encoding: .utf8)
        func waitForExit() {
            let deadline = uptime() + 1
            while process.isRunning && uptime() < deadline { Thread.sleep(forTimeInterval: 0.025) }
        }
        waitForExit()
        if process.isRunning { process.terminate(); waitForExit() }
        if process.isRunning { kill(process.processIdentifier, SIGKILL); waitForExit() }
    }

    func alive() throws {
        try checkCancelled()
        guard process.isRunning else { throw Failure("player exited (status \(process.terminationStatus))") }
    }

    func waitFor(_ label: String, seconds: Double = 8, _ ready: () throws -> Bool) throws {
        let deadline = uptime() + seconds
        repeat {
            try alive()
            if try ready() { return }
            Thread.sleep(forTimeInterval: 0.05)
        } while uptime() < deadline
        throw Failure("timed out: \(label)")
    }

    func status() -> Status? { Status(dir.appendingPathComponent("status")) }

    func command(_ name: String, state: String? = nil) throws {
        seq += 1
        try "\(seq) \(name)\n".write(to: dir.appendingPathComponent("command"), atomically: true, encoding: .utf8)
        try waitFor("\(name) acknowledgement \(seq)\(state.map { " in \($0)" } ?? "")") {
            guard let report = status(), report.seq == seq else { return false }
            guard report.outcome == "ok", report.state != "Failed" else {
                throw Failure("\(name): player reported \(report.outcome)/\(report.state)")
            }
            return state == nil || report.state == state
        }
    }

    func identifyWindow() throws {
        try waitFor("unique on-screen test window") {
            try preflight()
            let content: SCShareableContent = try boundedResult("list on-screen windows") {
                SCShareableContent.getExcludingDesktopWindows(true, onScreenWindowsOnly: true, completionHandler: $0)
            }
            let windows = content.windows.filter {
                $0.owningApplication?.processID == process.processIdentifier && $0.title == title && $0.windowLayer == 0
            }
            guard windows.count <= 1 else { throw Failure("ambiguous test-window identity") }
            windowID = windows.first?.windowID
            return windowID != nil
        }
    }

    func capture() throws -> Raster {
        try alive()
        try preflight()
        // Revalidate the exact window on each capture; never fall back to a display,
        // another window of the player, or a window whose ID has been recycled.
        let content: SCShareableContent = try boundedResult("revalidate test window") {
            SCShareableContent.getExcludingDesktopWindows(true, onScreenWindowsOnly: true, completionHandler: $0)
        }
        guard let window = content.windows.first(where: {
            $0.windowID == windowID && $0.owningApplication?.processID == process.processIdentifier &&
            $0.title == title && $0.windowLayer == 0
        }) else { throw Failure("identified test window is no longer on screen") }
        try alive()
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let configuration = SCStreamConfiguration()
        configuration.width = Int(filter.contentRect.width.rounded())
        configuration.height = Int(filter.contentRect.height.rounded())
        guard (740...800).contains(configuration.width), (520...600).contains(configuration.height) else {
            throw Failure("expected fixed-size test window, got \(configuration.width)x\(configuration.height)")
        }
        configuration.scalesToFit = true
        configuration.ignoreGlobalClipSingleWindow = true
        configuration.ignoreShadowsSingleWindow = true
        configuration.includeChildWindows = false
        configuration.showsCursor = false
        configuration.capturesAudio = false
        let image: CGImage = try boundedResult("capture test window \(window.windowID)") {
            SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration, completionHandler: $0)
        }
        guard image.width == configuration.width, image.height == configuration.height else {
            throw Failure("capture size \(image.width)x\(image.height) differs from configured window size")
        }
        return try Raster(image)
    }

    func awaitPicture(_ label: String, seconds: Double = 8, _ assertion: (Raster) throws -> Void) throws {
        var last = "no capture"
        do {
            try waitFor(label, seconds: seconds) {
                if status()?.state == "Failed" { throw Failure("player reported Failed") }
                let raster = try capture()
                do { try assertion(raster); return true }
                catch { last = String(describing: error); return false }
            }
        } catch let error as Failure {
            throw Failure("\(label): \(error); last pixel observation: \(last)")
        }
    }
}

private func exercise(_ binary: URL, backend: String, renderer: String, fixture: URL, portrait: Bool, work: URL) throws {
    let label = "\(renderer)/\(portrait ? "portrait" : "landscape")"
    try preflight()
    let run = try WindowRun(binary, fixture: fixture, dir: work.appendingPathComponent(label.replacingOccurrences(of: "/", with: "-")))
    defer { run.close() }
    do {
        try run.identifyWindow()
        try run.command("play")
        // Check the actual rendered quadrants, including the clockwise mapping
        // from the portrait fixture's track metadata, in both timeline phases.
        try run.awaitPicture("initial magenta", seconds: 7) {
            _ = try picture($0, portrait: portrait, phase: .magenta)
        }
        try run.awaitPicture("play advanced to cyan") {
            _ = try picture($0, portrait: portrait, phase: .cyan)
        }
        try run.command("pause", state: "Paused")
        try run.awaitPicture("paused on cyan") { _ = try picture($0, portrait: portrait, phase: .cyan) }
        try run.command("seek", state: "Paused")
        var reference: (Raster, Bounds)?
        try run.awaitPicture("backward paused seek to magenta") {
            reference = ($0, try picture($0, portrait: portrait, phase: .magenta))
        }
        // Seek lands at 2.6 s, <0.4 s of playback away from cyan. The hold
        // straddles that boundary rather than sampling deep inside a static phase.
        let holdUntil = uptime() + 1.4
        repeat {
            Thread.sleep(forTimeInterval: 0.2)
            _ = try picture(run.capture(), portrait: portrait, phase: .magenta)
        } while uptime() < holdUntil
        guard run.status()?.state == "Paused", let (before, bounds) = reference else {
            throw Failure("paused hold lost paused state")
        }
        try run.command("partial", state: "Paused")
        try run.awaitPicture("partially scrolled crop") { try clipping(before: before, bounds: bounds, after: $0, shift: 140) }
        try run.command("play", state: "Playing")
        try run.command("offscreen", state: "Stopped")
        if backend == "native-macos" {
            guard let report = run.status(), !report.hasPosition, !report.hasAspect else {
                throw Failure("fully scrolled native player retained a position or display aspect")
            }
        }
        print("PASS \(backend)/\(label): orientation/aspect, play advancement, pause/hold, seek, partial clipping, fully clipped stop")
    } catch let skip as NotRun {
        throw skip
    } catch {
        throw Failure("\(label): \(error)")
    }
}

private func exerciseRealMedia(_ binary: URL, backend: String, renderer: String, fixture: URL, work: URL) throws {
    let label = "\(renderer)-\(fixture.lastPathComponent)"
    let run = try WindowRun(binary, fixture: fixture, dir: work.appendingPathComponent(label))
    defer { run.close() }
    do {
        try run.identifyWindow()
        try run.command("play", state: "Playing")
        var first: [Int]?
        try run.awaitPicture("captured video changes", seconds: 12) { raster in
            guard run.status()?.hasAspect == true else { throw Failure("waiting for video") }
            // Compare an interior grid to avoid window chrome and the transport controls.
            var grid: [Int] = []
            for y in 3...10 {
                for x in 3...12 {
                    let i = ((raster.height * y / 16) * raster.width + raster.width * x / 16) * 4
                    grid.append(contentsOf: raster.bytes[i..<(i + 3)].map(Int.init))
                }
            }
            guard let baseline = first else {
                first = grid
                throw Failure("got first capture; waiting for a different frame")
            }
            guard zip(baseline, grid).filter({ abs($0.0 - $0.1) >= 20 }).count >= 12 else {
                throw Failure("interior pixels have not changed enough")
            }
        }
        print("PASS \(backend)/\(label): real-media playback produced changing window pixels")
    } catch let skip as NotRun {
        throw skip
    } catch {
        throw Failure("\(label): \(error)")
    }
}

@main enum CaptureE2E {
    static func main() {
        do {
            interrupt.install()
            let args = Array(CommandLine.arguments.dropFirst())
            if args.count == 2, args[0] == "--self-test" {
                try pixelSelfTest()
                try fixtureSelfTest(URL(fileURLWithPath: args[1], isDirectory: true))
                return
            }
            try preflight()
            if args == ["--preflight"] { return }
            guard args.count >= 4, ["native-macos", "ffmpeg"].contains(args[1]) else {
                throw Failure("expected work directory, backend, Glow/wgpu executables, and optional media paths")
            }
            let work = URL(fileURLWithPath: args[0], isDirectory: true)
            let backend = args[1]
            let players = Array(zip(["glow", "wgpu"], args[2..<4]))
            for portrait in [false, true] {
                let fixture = work.appendingPathComponent(portrait ? "portrait.mp4" : "landscape.mp4")
                try writeFixture(fixture, portrait: portrait, bakeRotation: backend == "ffmpeg")
                for (renderer, binary) in players {
                    try exercise(URL(fileURLWithPath: binary), backend: backend, renderer: renderer, fixture: fixture, portrait: portrait, work: work)
                }
            }
            for path in args.dropFirst(4) {
                for (renderer, binary) in players {
                    try exerciseRealMedia(URL(fileURLWithPath: binary), backend: backend, renderer: renderer,
                                          fixture: URL(fileURLWithPath: path), work: work)
                }
            }
        } catch let skip as NotRun {
            fputs("VIDEO-03 capture NOT RUN to completion: \(skip.reason)\n", stderr)
            exit(77)
        } catch {
            fputs("VIDEO-03 FAIL: \(error)\n", stderr)
            exit(1)
        }
    }
}
