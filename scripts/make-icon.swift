// Draws the Laras icon: five bars in a symmetric arch.
// "Laras" is the tuning/scale of a gamelan, and "selaras" means in harmony. The bars read as an audio
// level and as a row of gamelan keys; the symmetry is the harmony. White on black, brightest in the middle.
//
// Run: swift scripts/make-icon.swift   (writes assets/AppIcon.iconset, then run iconutil, see bundle.sh)

import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

func render(pixels: Int, draw: (CGContext) -> Void) -> CGImage {
    let space = CGColorSpace(name: CGColorSpace.sRGB)!
    let context = CGContext(data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0,
                            space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    context.setAllowsAntialiasing(true)
    context.interpolationQuality = .high
    draw(context)
    return context.makeImage()!
}

func writePNG(_ image: CGImage, to path: String) {
    let destination = CGImageDestinationCreateWithURL(URL(fileURLWithPath: path) as CFURL, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(destination, image, nil)
    CGImageDestinationFinalize(destination)
}

func gray(_ level: Int, alpha: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: CGFloat(level) / 255, green: CGFloat(level) / 255, blue: CGFloat(level) / 255, alpha: alpha)
}

/// Five rounded bars centered in a square of `side` units, tallest in the middle.
func drawBars(_ context: CGContext, side: CGFloat, barWidth: CGFloat, gap: CGFloat, heights: [CGFloat], colors: [CGColor]) {
    let total = CGFloat(heights.count) * barWidth + CGFloat(heights.count - 1) * gap
    var x = (side - total) / 2
    for (index, height) in heights.enumerated() {
        let bar = CGRect(x: x, y: (side - height) / 2, width: barWidth, height: height)
        context.setFillColor(colors[index])
        context.addPath(CGPath(roundedRect: bar, cornerWidth: barWidth / 2, cornerHeight: barWidth / 2, transform: nil))
        context.fillPath()
        x += barWidth + gap
    }
}

/// App icon, drawn in a 1024 grid and scaled to `pixels`.
func appIcon(pixels: Int) -> CGImage {
    render(pixels: pixels) { context in
        let scale = CGFloat(pixels) / 1024
        context.scaleBy(x: scale, y: scale)

        // macOS icon grid: an 824 square with rounded corners inside the 1024 canvas.
        let plate = CGRect(x: 100, y: 100, width: 824, height: 824)
        let plateShape = CGPath(roundedRect: plate, cornerWidth: 185, cornerHeight: 185, transform: nil)
        context.addPath(plateShape)
        context.setFillColor(gray(0x00))
        context.fillPath()
        context.addPath(CGPath(roundedRect: plate.insetBy(dx: 3, dy: 3), cornerWidth: 182, cornerHeight: 182, transform: nil))
        context.setStrokeColor(gray(0x26))
        context.setLineWidth(6)
        context.strokePath()

        drawBars(context, side: 1024, barWidth: 62, gap: 44,
                 heights: [170, 300, 440, 300, 170],
                 colors: [gray(0x6E), gray(0xB0), gray(0xFF), gray(0xB0), gray(0x6E)])
    }
}

/// Menu bar icon: black on transparent, macOS tints it. 36 px = 18 pt at 2x.
func menuBarIcon(pixels: Int) -> CGImage {
    render(pixels: pixels) { context in
        let scale = CGFloat(pixels) / 36
        context.scaleBy(x: scale, y: scale)
        drawBars(context, side: 36, barWidth: 4, gap: 3, heights: [10, 18, 28, 18, 10],
                 colors: Array(repeating: gray(0x00), count: 5))
    }
}

let iconset = "assets/AppIcon.iconset"
for (name, pixels) in [("icon_16x16", 16), ("icon_16x16@2x", 32), ("icon_32x32", 32), ("icon_32x32@2x", 64),
                       ("icon_128x128", 128), ("icon_128x128@2x", 256), ("icon_256x256", 256), ("icon_256x256@2x", 512),
                       ("icon_512x512", 512), ("icon_512x512@2x", 1024)] {
    writePNG(appIcon(pixels: pixels), to: "\(iconset)/\(name).png")
}
writePNG(menuBarIcon(pixels: 36), to: "assets/menubar@2x.png")
writePNG(appIcon(pixels: 512), to: "assets/preview.png")
print("icons written")
