// sckframes: count the frames a macOS window shows, from the outside (ScreenCaptureKit).
//
// The gaming scoreboard (scripts/scoreboard.py) measures CrossOver (and VMMate's
// `desktop` display) this way: engines that draw into real macOS windows have no frame
// file to read, so we watch the window server. An SCStream on one window delivers a
// sample per window-server update; `SCFrameStatus.complete` means the window has new
// content, `.idle` means nothing changed. For every complete frame we record its
// display time and a hash of every 4th pixel row of its interior (so "updates" and "frames whose pixels
// changed" can both be counted).
//
// Limits: capped at the display's refresh
// rate (WindowServer composites at most once per refresh); frame times are composite
// times, not the app's present times; a hidden or minimised window may be throttled by
// macOS; the stream itself costs CPU in WindowServer and in this helper (not counted
// in the environment's CPU). Needs the Screen Recording permission of the process that
// runs it (the terminal or IDE), like VMMate's host screenshots.
//
// Usage: sckframes --title REGEX [--pid N]... [--seconds S] [--max-width W] [--activate]
// Prints one JSON object: {"window": {...}, "frames": [[t_s, changed], ...], "idle": n}
// or {"error": "..."}; exit 0 either way (errors are data for the scoreboard).

import AppKit
import CoreMedia
import CoreVideo
import Foundation
import ScreenCaptureKit

func emit(_ obj: [String: Any]) -> Never {
    let data = try! JSONSerialization.data(withJSONObject: obj, options: [])
    FileHandle.standardOutput.write(data)
    FileHandle.standardOutput.write("\n".data(using: .utf8)!)
    exit(0)
}

var titleRe = "."
var pids: [Int32] = []
var seconds = 10.0
var maxWidth = 640
var activate = false
var it = CommandLine.arguments.dropFirst().makeIterator()
while let a = it.next() {
    switch a {
    case "--title": titleRe = it.next() ?? "."
    case "--pid": if let p = it.next(), let v = Int32(p) { pids.append(v) }
    case "--seconds": seconds = Double(it.next() ?? "10") ?? 10
    case "--max-width": maxWidth = Int(it.next() ?? "640") ?? 640
    case "--activate": activate = true
    default: emit(["error": "unknown argument \(a)"])
    }
}
guard let re = try? NSRegularExpression(pattern: titleRe, options: [.caseInsensitive]) else {
    emit(["error": "bad title regex"])
}

var timebase = mach_timebase_info_data_t()
mach_timebase_info(&timebase)
func machSeconds(_ t: UInt64) -> Double {
    Double(t) * Double(timebase.numer) / Double(timebase.denom) / 1e9
}

final class Counter: NSObject, SCStreamOutput, SCStreamDelegate {
    let lock = NSLock()
    var frames: [[Double]] = []
    var idle = 0
    var lastHash: UInt64 = 0
    var stopped: String?

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen,
              let atts = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let info = atts.first,
              let raw = info[.status] as? Int,
              let status = SCFrameStatus(rawValue: raw)
        else { return }
        if status != .complete {
            lock.lock(); idle += 1; lock.unlock()
            return
        }
        let t: Double
        if let d = info[.displayTime] as? UInt64 {
            t = machSeconds(d)
        } else {
            t = machSeconds(mach_absolute_time())
        }
        var h: UInt64 = 1469598103934665603
        if let pb = CMSampleBufferGetImageBuffer(sb) {
            CVPixelBufferLockBaseAddress(pb, .readOnly)
            if let base = CVPixelBufferGetBaseAddress(pb) {
                let w = CVPixelBufferGetWidth(pb), hgt = CVPixelBufferGetHeight(pb)
                let bpr = CVPixelBufferGetBytesPerRow(pb)
                let p = base.assumingMemoryBound(to: UInt32.self)
                // Every 4th row of the interior (the stream is scaled to <= max-width
                // pixels). The outer 1 % (>= 4 px) on each side is left out: the window
                // server re-composites a window's edge rows slightly differently from one
                // update to the next (measured on CrossOver Brogue: only the bottom 2 rows,
                // ~800 pixels by a few levels, changed at every 60 Hz update between the
                // game's 20 frames/s), which counted as changed frames (bug fixed in
                // METHOD_VERSION 2 of scripts/scoreboard.py).
                let my = max(4, hgt / 100), mx = max(4, w / 100)
                for y in stride(from: my, to: max(my, hgt - my), by: 4) {
                    let row = p + y * bpr / 4
                    for x in mx..<max(mx, w - mx) {
                        h = (h ^ UInt64(row[x])) &* 1099511628211
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(pb, .readOnly)
        }
        lock.lock()
        frames.append([t, h != lastHash ? 1 : 0])
        lastHash = h
        lock.unlock()
    }

    func snapshot() -> ([[Double]], Int, String?) {
        lock.lock()
        defer { lock.unlock() }
        return (frames, idle, stopped)
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        lock.lock(); stopped = "\(error)"; lock.unlock()
    }
}

// Never make macOS ask for Screen Recording (vmmate never asks for Accessibility, Input
// Monitoring or Screen Recording; docs/designs/mac-file-grants.md): without the permission,
// report it and stop before ScreenCaptureKit would raise the prompt.
if !CGPreflightScreenCaptureAccess() {
    print("{\"error\": \"no Screen Recording permission for this terminal; sckframes does not ask for it\"}")
    exit(0)
}
// ScreenCaptureKit needs a CoreGraphics connection (a CLI has none until AppKit makes it).
_ = NSApplication.shared
let counter = Counter()
let queue = DispatchQueue(label: "sckframes")
Task {
    do {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        let cands = content.windows.filter { w in
            guard w.windowLayer == 0, w.frame.width >= 64, w.frame.height >= 64 else { return false }
            let title = w.title ?? ""
            guard re.firstMatch(in: title, range: NSRange(title.startIndex..., in: title)) != nil else { return false }
            if !pids.isEmpty {
                guard let p = w.owningApplication?.processID, pids.contains(p) else { return false }
            }
            return true
        }
        guard let win = cands.max(by: { a, b in
            (a.isOnScreen ? 1 : 0, a.frame.width * a.frame.height) < (b.isOnScreen ? 1 : 0, b.frame.width * b.frame.height)
        }) else {
            emit(["error": "no window matching /\(titleRe)/"])
        }
        var activated: Any = NSNull()
        if activate, let pid = win.owningApplication?.processID, let app = NSRunningApplication(processIdentifier: pid) {
            // macOS throttles a game whose window is covered (occlusion): the user's view
            // of a game is frontmost, so the scoreboard measures it that way.
            activated = app.activate(options: [.activateAllWindows])
            try await Task.sleep(nanoseconds: 1_000_000_000)
        }
        let cfg = SCStreamConfiguration()
        let scale = min(1.0, Double(maxWidth) / Double(win.frame.width))
        cfg.width = max(64, Int(Double(win.frame.width) * scale))
        cfg.height = max(64, Int(Double(win.frame.height) * scale))
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: 240)
        cfg.queueDepth = 8
        cfg.showsCursor = false
        cfg.pixelFormat = kCVPixelFormatType_32BGRA
        let stream = SCStream(filter: SCContentFilter(desktopIndependentWindow: win), configuration: cfg, delegate: counter)
        try stream.addStreamOutput(counter, type: .screen, sampleHandlerQueue: queue)
        try await stream.startCapture()
        let t0 = machSeconds(mach_absolute_time())
        // Sample which app is in front every 250 ms: macOS throttles a game that loses the
        // front (another window covers it), so the scoreboard rejects such a measurement.
        let gamePid = win.owningApplication?.processID ?? -1
        var front = 0, checks = 0, trace = ""
        while machSeconds(mach_absolute_time()) - t0 < seconds {
            try await Task.sleep(nanoseconds: 250_000_000)
            let fp = await MainActor.run { NSWorkspace.shared.frontmostApplication?.processIdentifier ?? -2 }
            checks += 1
            if fp == gamePid { front += 1 }
            trace += fp == gamePid ? "1" : "0"
        }
        let t1 = machSeconds(mach_absolute_time())
        try? await stream.stopCapture()
        let (frames, idle, stopped) = counter.snapshot()
        let out: [String: Any] = [
            "window": ["id": win.windowID, "title": win.title ?? "", "pid": win.owningApplication?.processID ?? 0,
                       "app": win.owningApplication?.applicationName ?? "", "width": win.frame.width,
                       "height": win.frame.height, "onscreen": win.isOnScreen],
            "activated": activated, "front_fraction": checks > 0 ? Double(front) / Double(checks) : 0, "front_trace": trace, "t0": t0, "t1": t1, "frames": frames, "idle": idle,
            "stream_error": stopped ?? NSNull(),
        ]
        emit(out)
    } catch {
        emit(["error": "\(error)"])
    }
}
RunLoop.main.run()
