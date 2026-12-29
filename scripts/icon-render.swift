// Render an SVG to a square or sized PNG with AppKit's own SVG support (CoreSVG).
// Used by scripts/build-icons.sh: icon-render <in.svg> <out.png> <width px> [height px]
// No network, no third-party code; the output is sRGB RGBA, 72 dpi metadata.
import AppKit

let a = CommandLine.arguments
guard a.count >= 4, let w = Int(a[3]), w > 0, w <= 4096 else {
    FileHandle.standardError.write("usage: icon-render <in.svg> <out.png> <width> [height]\n".data(using: .utf8)!)
    exit(2)
}
let h = a.count >= 5 ? (Int(a[4]) ?? w) : w
guard h > 0, h <= 4096 else { exit(2) }
guard let img = NSImage(contentsOfFile: a[1]), img.isValid else {
    FileHandle.standardError.write("icon-render: cannot load \(a[1])\n".data(using: .utf8)!)
    exit(1)
}
guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: w, pixelsHigh: h, bitsPerSample: 8,
                                 samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                 colorSpaceName: .calibratedRGB, bytesPerRow: 0, bitsPerPixel: 0)
else { exit(1) }
rep.size = NSSize(width: w, height: h)
NSGraphicsContext.saveGraphicsState()
let ctx = NSGraphicsContext(bitmapImageRep: rep)!
NSGraphicsContext.current = ctx
ctx.imageInterpolation = .high
ctx.shouldAntialias = true
NSColor.clear.set()
NSRect(x: 0, y: 0, width: w, height: h).fill()
img.draw(in: NSRect(x: 0, y: 0, width: w, height: h), from: .zero, operation: .sourceOver, fraction: 1.0)
NSGraphicsContext.restoreGraphicsState()
let srgb = rep.converting(to: .sRGB, renderingIntent: .default) ?? rep
guard let png = srgb.representation(using: .png, properties: [:]) else { exit(1) }
do { try png.write(to: URL(fileURLWithPath: a[2]), options: .atomic) } catch {
    FileHandle.standardError.write("icon-render: \(error)\n".data(using: .utf8)!)
    exit(1)
}
