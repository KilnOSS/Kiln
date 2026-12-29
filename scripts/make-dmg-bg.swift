import AppKit
import Foundation

// Usage: swift scripts/make-dmg-bg.swift <output-path.png> <version>
let args = CommandLine.arguments
let outPath = args.count > 1 ? args[1] : ".build/dmg-bg.png"
let version = args.count > 2 ? args[2] : ""

// Logical window size: 660 x 400. Render at 2x (1320 x 800) for Retina sharpness.
let logicalW: CGFloat = 660
let logicalH: CGFloat = 400
let scale: CGFloat = 2
let pixelW = Int(logicalW * scale)
let pixelH = Int(logicalH * scale)

guard let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil,
    pixelsWide: pixelW,
    pixelsHigh: pixelH,
    bitsPerSample: 8,
    samplesPerPixel: 4,
    hasAlpha: true,
    isPlanar: false,
    colorSpaceName: .deviceRGB,
    bytesPerRow: 0,
    bitsPerPixel: 0
) else {
    fputs("Failed to create bitmap\n", stderr)
    exit(1)
}
rep.size = NSSize(width: logicalW, height: logicalH)

NSGraphicsContext.saveGraphicsState()
let ctx = NSGraphicsContext(bitmapImageRep: rep)!
NSGraphicsContext.current = ctx
let cg = ctx.cgContext
// Note: rep.size is already logical (660x400) while pixel dimensions are 2x (1320x800),
// so AppKit's bitmap context is already scaled to 2x. Do not call cg.scaleBy again.

let bounds = CGRect(x: 0, y: 0, width: logicalW, height: logicalH)
let colorSpace = CGColorSpaceCreateDeviceRGB()

// 1. Base dark gradient (deep charcoal -> near black)
let bgColors = [
    CGColor(red: 0.085, green: 0.088, blue: 0.102, alpha: 1.0),
    CGColor(red: 0.055, green: 0.057, blue: 0.068, alpha: 1.0),
] as CFArray
if let bgGrad = CGGradient(colorsSpace: colorSpace, colors: bgColors, locations: [0, 1]) {
    cg.drawLinearGradient(bgGrad, start: CGPoint(x: 0, y: logicalH), end: CGPoint(x: 0, y: 0), options: [])
}

// Note: CoreGraphics origin is bottom-left.
// Finder icon positions are top-left:
//   Kiln.app     -> (175, 195) -> CG y = 400 - 195 = 205
//   Applications -> (485, 195) -> CG y = 400 - 195 = 205
let iconY: CGFloat = logicalH - 195

// 2. Subtle warm ember glow behind Kiln icon
let emberColors = [
    CGColor(red: 0.96, green: 0.52, blue: 0.18, alpha: 0.22),
    CGColor(red: 0.92, green: 0.34, blue: 0.12, alpha: 0.08),
    CGColor(red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0),
] as CFArray
if let ember = CGGradient(colorsSpace: colorSpace, colors: emberColors, locations: [0, 0.45, 1]) {
    let center = CGPoint(x: 175, y: iconY + 8)
    cg.drawRadialGradient(ember, startCenter: center, startRadius: 0, endCenter: center, endRadius: 190, options: [])
}

// 3. Subtle cool sky glow behind Applications icon
let skyColors = [
    CGColor(red: 0.28, green: 0.58, blue: 0.98, alpha: 0.18),
    CGColor(red: 0.20, green: 0.42, blue: 0.85, alpha: 0.06),
    CGColor(red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0),
] as CFArray
if let sky = CGGradient(colorsSpace: colorSpace, colors: skyColors, locations: [0, 0.45, 1]) {
    let center = CGPoint(x: 485, y: iconY + 8)
    cg.drawRadialGradient(sky, startCenter: center, startRadius: 0, endCenter: center, endRadius: 190, options: [])
}

// 4. Faint dot grid texture
cg.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.032))
let spacing: CGFloat = 24
var y: CGFloat = spacing / 2
while y < logicalH {
    var x: CGFloat = spacing / 2
    while x < logicalW {
        cg.fillEllipse(in: CGRect(x: x - 0.65, y: y - 0.65, width: 1.3, height: 1.3))
        x += spacing
    }
    y += spacing
}

// 5. Soft rounded pedestals behind each icon
func drawPedestal(centerX: CGFloat, centerY: CGFloat, tint: CGColor) {
    let size: CGFloat = 148
    let rect = CGRect(x: centerX - size / 2, y: centerY - size / 2 + 8, width: size, height: size)
    let path = CGPath(roundedRect: rect, cornerWidth: 32, cornerHeight: 32, transform: nil)
    cg.saveGState()
    cg.addPath(path)
    cg.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.035))
    cg.fillPath()
    cg.addPath(path)
    cg.setStrokeColor(tint)
    cg.setLineWidth(1.0)
    cg.strokePath()
    cg.restoreGState()
}
drawPedestal(centerX: 175, centerY: iconY, tint: CGColor(red: 1.0, green: 0.72, blue: 0.42, alpha: 0.16))
drawPedestal(centerX: 485, centerY: iconY, tint: CGColor(red: 0.56, green: 0.78, blue: 1.0, alpha: 0.16))

// 6. Crisp arrow between Kiln and Applications
let arrowStartX: CGFloat = 278
let arrowEndX: CGFloat = 382
let arrowY: CGFloat = iconY + 8

cg.saveGState()
let linePath = CGMutablePath()
linePath.move(to: CGPoint(x: arrowStartX, y: arrowY))
linePath.addLine(to: CGPoint(x: arrowEndX - 10, y: arrowY))
cg.addPath(linePath)
cg.setLineWidth(2.5)
cg.setLineCap(.round)
cg.replacePathWithStrokedPath()
cg.clip()

let arrowColors = [
    CGColor(red: 0.98, green: 0.62, blue: 0.25, alpha: 0.85),
    CGColor(red: 0.95, green: 0.95, blue: 0.97, alpha: 0.92),
    CGColor(red: 0.45, green: 0.72, blue: 1.0, alpha: 0.85),
] as CFArray
if let arrowGrad = CGGradient(colorsSpace: colorSpace, colors: arrowColors, locations: [0, 0.5, 1]) {
    cg.drawLinearGradient(
        arrowGrad,
        start: CGPoint(x: arrowStartX, y: arrowY),
        end: CGPoint(x: arrowEndX, y: arrowY),
        options: []
    )
}
cg.restoreGState()

// Arrowhead
cg.saveGState()
let headPath = CGMutablePath()
headPath.move(to: CGPoint(x: arrowEndX - 14, y: arrowY + 9))
headPath.addLine(to: CGPoint(x: arrowEndX - 2, y: arrowY))
headPath.addLine(to: CGPoint(x: arrowEndX - 14, y: arrowY - 9))
cg.addPath(headPath)
cg.setStrokeColor(CGColor(red: 0.52, green: 0.76, blue: 1.0, alpha: 0.9))
cg.setLineWidth(2.5)
cg.setLineCap(.round)
cg.setLineJoin(.round)
cg.strokePath()
cg.restoreGState()

// 7. Helper to draw centered text
func drawCenteredText(_ text: String, y: CGFloat, font: NSFont, color: NSColor, tracking: CGFloat = 0) {
    let attrs: [NSAttributedString.Key: Any] = [
        .font: font,
        .foregroundColor: color,
        .kern: tracking,
    ]
    let str = NSAttributedString(string: text, attributes: attrs)
    let size = str.size()
    str.draw(at: NSPoint(x: (logicalW - size.width) / 2, y: y))
}

// Top title
drawCenteredText(
    "Install Kiln",
    y: logicalH - 64,
    font: NSFont.systemFont(ofSize: 22, weight: .semibold),
    color: NSColor(white: 0.96, alpha: 0.95),
    tracking: -0.3
)

// Bottom instruction
drawCenteredText(
    "Drag Kiln into Applications to install",
    y: 58,
    font: NSFont.systemFont(ofSize: 13.5, weight: .medium),
    color: NSColor(white: 0.78, alpha: 0.85)
)

// Subtle version tag at very bottom
if !version.isEmpty {
    drawCenteredText(
        "Kiln \(version)  ·  Apple Silicon  ·  macOS 14+",
        y: 34,
        font: NSFont.systemFont(ofSize: 11, weight: .regular),
        color: NSColor(white: 0.52, alpha: 0.72),
        tracking: 0.2
    )
}

// 8. Subtle inner top highlight line
cg.setStrokeColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.06))
cg.setLineWidth(1)
cg.strokeLineSegments(between: [
    CGPoint(x: 0, y: logicalH - 0.5),
    CGPoint(x: logicalW, y: logicalH - 0.5),
])

NSGraphicsContext.restoreGraphicsState()

guard let png = rep.representation(using: .png, properties: [:]) else {
    fputs("Failed to encode PNG\n", stderr)
    exit(1)
}
try png.write(to: URL(fileURLWithPath: outPath))
print("Wrote \(outPath) (\(pixelW)x\(pixelH))")
