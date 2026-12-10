import AppKit
import CoreGraphics
import Foundation

// Original, reproducible vector artwork; no external assets or dependencies.
func png(_ size: Int) -> Data {
    let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    let ctx = CGContext(data: nil, width: size, height: size, bitsPerComponent: 8,
                        bytesPerRow: size * 4, space: colorSpace,
                        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    ctx.scaleBy(x: CGFloat(size), y: CGFloat(size))
    let outer = CGPath(roundedRect: CGRect(x: 0.07, y: 0.07, width: 0.86, height: 0.86),
                       cornerWidth: 0.205, cornerHeight: 0.205, transform: nil)
    ctx.saveGState()
    ctx.addPath(outer)
    ctx.clip()
    let colors = [CGColor(red: 0.035, green: 0.105, blue: 0.20, alpha: 1),
                  CGColor(red: 0.055, green: 0.35, blue: 0.43, alpha: 1),
                  CGColor(red: 0.10, green: 0.66, blue: 0.59, alpha: 1)] as CFArray
    let gradient = CGGradient(colorsSpace: colorSpace, colors: colors, locations: [0, 0.65, 1])!
    ctx.drawLinearGradient(gradient, start: CGPoint(x: 0.14, y: 0.08),
                           end: CGPoint(x: 0.88, y: 0.92), options: [])
    ctx.restoreGState()
    ctx.setStrokeColor(CGColor(red: 0.78, green: 0.98, blue: 0.95, alpha: 0.24))
    ctx.setLineWidth(0.012)
    ctx.addPath(CGPath(roundedRect: CGRect(x: 0.078, y: 0.078, width: 0.844, height: 0.844),
                      cornerWidth: 0.198, cornerHeight: 0.198, transform: nil))
    ctx.strokePath()
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.setLineWidth(0.065)
    ctx.setStrokeColor(CGColor(red: 0.91, green: 0.99, blue: 1, alpha: 1))
    // Terminal chevron and baseline.
    ctx.move(to: CGPoint(x: 0.27, y: 0.62))
    ctx.addLine(to: CGPoint(x: 0.43, y: 0.49))
    ctx.addLine(to: CGPoint(x: 0.27, y: 0.36))
    ctx.move(to: CGPoint(x: 0.49, y: 0.35))
    ctx.addLine(to: CGPoint(x: 0.72, y: 0.35))
    ctx.strokePath()
    // Plus mark: independent, high contrast even at small sizes.
    ctx.setStrokeColor(CGColor(red: 0.70, green: 1.0, blue: 0.80, alpha: 1))
    ctx.setLineWidth(0.060)
    ctx.move(to: CGPoint(x: 0.65, y: 0.55))
    ctx.addLine(to: CGPoint(x: 0.65, y: 0.76))
    ctx.move(to: CGPoint(x: 0.545, y: 0.655))
    ctx.addLine(to: CGPoint(x: 0.755, y: 0.655))
    ctx.strokePath()
    return NSBitmapImageRep(cgImage: ctx.makeImage()!).representation(using: .png, properties: [:])!
}

func be32(_ value: Int) -> Data {
    var v = UInt32(value).bigEndian
    return withUnsafeBytes(of: &v) { Data($0) }
}
guard CommandLine.arguments.count == 3 else {
    fatalError("Usage: make-icon OUTPUT.icns PREVIEW.png")
}
var body = Data()
for (size, kind) in [(16,"icp4"), (32,"icp5"), (64,"icp6"), (128,"ic07"), (256,"ic08"), (512,"ic09"), (1024,"ic10")] {
    let image = png(size)
    body.append(Data(kind.utf8))
    body.append(be32(image.count + 8))
    body.append(image)
}
var result = Data("icns".utf8)
result.append(be32(body.count + 8))
result.append(body)
try result.write(to: URL(fileURLWithPath: CommandLine.arguments[1]), options: .atomic)
try png(512).write(to: URL(fileURLWithPath: CommandLine.arguments[2]), options: .atomic)
guard let icon = NSImage(contentsOfFile: CommandLine.arguments[1]), icon.isValid else {
    fatalError("Generated ICNS could not be decoded")
}
print("Original app icon generated and decoded: \(result.count) bytes")
