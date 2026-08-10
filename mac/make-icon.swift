#!/usr/bin/swift
// Generates AppleCider.icns: apple-green → cider-amber gradient squircle with
// the archivebox symbol. Run from mac/: `swift make-icon.swift`.

import AppKit

func drawIcon(size: CGFloat) -> NSImage {
    let image = NSImage(size: NSSize(width: size, height: size))
    image.lockFocus()

    // macOS icon grid: content inset ~10% on each side.
    let inset = size * 0.1
    let rect = NSRect(x: inset, y: inset, width: size - 2 * inset, height: size - 2 * inset)
    let radius = rect.width * 0.225
    let squircle = NSBezierPath(roundedRect: rect, xRadius: radius, yRadius: radius)

    let gradient = NSGradient(
        colors: [
            NSColor(calibratedRed: 0.55, green: 0.78, blue: 0.25, alpha: 1.0),
            NSColor(calibratedRed: 0.80, green: 0.52, blue: 0.10, alpha: 1.0),
        ]
    )!
    gradient.draw(in: squircle, angle: -70)

    // Subtle inner shadow line for depth.
    NSColor.black.withAlphaComponent(0.12).setStroke()
    squircle.lineWidth = size * 0.008
    squircle.stroke()

    // The archivebox symbol, white, centered.
    let config = NSImage.SymbolConfiguration(
        pointSize: size * 0.42, weight: .medium, scale: .large)
    if let symbol = NSImage(systemSymbolName: "archivebox.fill", accessibilityDescription: nil)?
        .withSymbolConfiguration(config)
    {
        let tinted = NSImage(size: symbol.size)
        tinted.lockFocus()
        NSColor.white.set()
        let symbolRect = NSRect(origin: .zero, size: symbol.size)
        symbol.draw(in: symbolRect)
        symbolRect.fill(using: .sourceAtop)
        tinted.unlockFocus()

        let drawSize = NSSize(
            width: tinted.size.width * (size * 0.5 / tinted.size.height),
            height: size * 0.5)
        let origin = NSPoint(
            x: (size - drawSize.width) / 2,
            y: (size - drawSize.height) / 2)
        tinted.draw(
            in: NSRect(origin: origin, size: drawSize),
            from: .zero, operation: .sourceOver, fraction: 1.0)
    }

    image.unlockFocus()
    return image
}

func writePNG(_ image: NSImage, to url: URL, pixels: Int) {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: pixels, pixelsHigh: pixels, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
        bytesPerRow: 0, bitsPerPixel: 0)!
    rep.size = NSSize(width: pixels, height: pixels)
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    image.draw(in: NSRect(x: 0, y: 0, width: pixels, height: pixels))
    NSGraphicsContext.restoreGraphicsState()
    try! rep.representation(using: .png, properties: [:])!.write(to: url)
}

let iconset = URL(fileURLWithPath: "AppleCider.iconset")
try? FileManager.default.removeItem(at: iconset)
try! FileManager.default.createDirectory(at: iconset, withIntermediateDirectories: true)

for base in [16, 32, 128, 256, 512] {
    let image = drawIcon(size: CGFloat(base))
    writePNG(image, to: iconset.appendingPathComponent("icon_\(base)x\(base).png"), pixels: base)
    writePNG(
        drawIcon(size: CGFloat(base * 2)),
        to: iconset.appendingPathComponent("icon_\(base)x\(base)@2x.png"), pixels: base * 2)
}

let task = Process()
task.launchPath = "/usr/bin/iconutil"
task.arguments = ["-c", "icns", "AppleCider.iconset", "-o", "AppleCider.icns"]
task.launch()
task.waitUntilExit()
try? FileManager.default.removeItem(at: iconset)
print(task.terminationStatus == 0 ? "wrote AppleCider.icns" : "iconutil failed")
