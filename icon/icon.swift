import AppKit
import SwiftUI

// Draws the Cargo icon at 1024 px: a prompt whose cursor is a small shipping container.
//   swift icon.swift <out.png>
let side: CGFloat = 1024
let srgb = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: nil, width: Int(side), height: Int(side), bitsPerComponent: 8,
                    bytesPerRow: 0, space: srgb,
                    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
// Work from the top left, like the design grid.
ctx.translateBy(x: 0, y: side)
ctx.scaleBy(x: 1, y: -1)

func rgb(_ hex: UInt32, _ alpha: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: alpha)
}
let white: UInt32 = 0xFFFFFF, black: UInt32 = 0x000000
func gradient(_ stops: [(CGFloat, CGColor)]) -> CGGradient {
    CGGradient(colorsSpace: srgb, colors: stops.map { $0.1 } as CFArray, locations: stops.map { $0.0 })!
}
func down(_ stops: [(CGFloat, CGColor)], from top: CGFloat, to bottom: CGFloat) {
    ctx.drawLinearGradient(gradient(stops), start: CGPoint(x: 0, y: top), end: CGPoint(x: 0, y: bottom),
                           options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
}
func across(_ stops: [(CGFloat, CGColor)], from left: CGFloat, to right: CGFloat) {
    ctx.drawLinearGradient(gradient(stops), start: CGPoint(x: left, y: 0), end: CGPoint(x: right, y: 0),
                           options: [])
}
func clipped(to path: CGPath, _ draw: () -> Void) {
    ctx.saveGState(); ctx.addPath(path); ctx.clip(); draw(); ctx.restoreGState()
}
func clipped(to rect: CGRect, _ draw: () -> Void) { clipped(to: CGPath(rect: rect, transform: nil), draw) }

// The Mac icon body: 824 px inside the 1024 canvas, continuous corners.
let body = CGRect(x: 100, y: 100, width: 824, height: 824)
let shape = Path(roundedRect: body, cornerRadius: 186, style: .continuous).cgPath

// The body, the prompt, the container's two ends, and how strongly its ribs catch the light.
let look = (top: UInt32(0x35332F), bottom: UInt32(0x141413), mark: UInt32(0xF3EFE6),
            cursorTop: UInt32(0xEB9169), cursorBottom: UInt32(0xC25E3C), lit: CGFloat(0.10), shade: CGFloat(0.30))

// The body and the shadow it casts.
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -12), blur: 26, color: rgb(black, 0.34))
ctx.addPath(shape); ctx.setFillColor(rgb(look.bottom)); ctx.fillPath()
ctx.restoreGState()

/// Vertical ribs, lit from the left: each has a face, a shaded fall, a recess and a lit rise.
func ribs(in field: CGRect, count: Int, strength: CGFloat = 1) {
    let period = field.width / CGFloat(count)
    let lit = look.lit * strength, shade = look.shade * strength
    for index in 0..<count {
        let x = field.minX + CGFloat(index) * period
        clipped(to: CGRect(x: x, y: field.minY, width: period + 0.5, height: field.height)) {
            across([(0.00, rgb(white, lit * 0.30)), (0.32, rgb(white, lit * 0.30)),
                    (0.41, rgb(black, shade)), (0.50, rgb(black, shade * 0.50)),
                    (0.82, rgb(black, shade * 0.50)), (0.91, rgb(white, lit)),
                    (1.00, rgb(white, lit * 0.30))], from: x, to: x + period)
        }
    }
}

clipped(to: shape) {
    down([(0, rgb(look.top)), (1, rgb(look.bottom))], from: body.minY, to: body.maxY)

    do {
        // A prompt, and a small container where the cursor waits.
        ctx.saveGState()
        ctx.setShadow(offset: CGSize(width: 0, height: -8), blur: 20, color: rgb(black, 0.30))
        ctx.setStrokeColor(rgb(look.mark)); ctx.setLineWidth(70)
        ctx.setLineCap(.round); ctx.setLineJoin(.round)
        ctx.move(to: CGPoint(x: 306, y: 366)); ctx.addLine(to: CGPoint(x: 462, y: 512))
        ctx.addLine(to: CGPoint(x: 306, y: 658)); ctx.strokePath()
        ctx.restoreGState()

        let box = CGRect(x: 512, y: 580, width: 244, height: 114)
        let boxPath = CGPath(roundedRect: box, cornerWidth: 16, cornerHeight: 16, transform: nil)
        ctx.saveGState()
        ctx.setShadow(offset: .zero, blur: 46, color: rgb(look.cursorTop, 0.60))
        ctx.addPath(boxPath); ctx.setFillColor(rgb(look.cursorBottom)); ctx.fillPath()
        ctx.restoreGState()
        clipped(to: boxPath) {
            down([(0, rgb(look.cursorTop)), (1, rgb(look.cursorBottom))], from: box.minY, to: box.maxY)
            let field = box.insetBy(dx: 0, dy: 16)
            clipped(to: field) { ribs(in: field, count: 6, strength: 1.5) }
            ctx.setFillColor(rgb(black, 0.14))
            ctx.fill(CGRect(x: box.minX, y: box.minY, width: box.width, height: 16))
            ctx.fill(CGRect(x: box.minX, y: box.maxY - 16, width: box.width, height: 16))
        }
    }

    // One light, high and to the left; the bottom falls into shade.
    ctx.drawRadialGradient(gradient([(0, rgb(white, 0.18)), (1, rgb(white, 0))]),
                           startCenter: CGPoint(x: 330, y: 210), startRadius: 0,
                           endCenter: CGPoint(x: 330, y: 210), endRadius: 720, options: [])
    down([(0, rgb(black, 0)), (1, rgb(black, 0.22))], from: 600, to: body.maxY)

    // A lit top edge fading into a shaded bottom edge gives the body its thickness.
    clipped(to: shape.copy(strokingWithWidth: 9, lineCap: .butt, lineJoin: .round, miterLimit: 10)) {
        down([(0, rgb(white, 0.34)), (0.42, rgb(white, 0)), (0.62, rgb(black, 0)), (1, rgb(black, 0.28))],
             from: body.minY, to: body.maxY)
    }
}

let png = NSBitmapImageRep(cgImage: ctx.makeImage()!).representation(using: .png, properties: [:])!
try! png.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
