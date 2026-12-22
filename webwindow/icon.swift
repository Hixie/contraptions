import AppKit
import CoreGraphics

private let masterIconPixels = 1024

private let standardIconsetSizes: [(pixels: Int, names: [String])] = [
    (16, ["icon_16x16.png"]),
    (32, ["icon_16x16@2x.png", "icon_32x32.png"]),
    (64, ["icon_32x32@2x.png"]),
    (128, ["icon_128x128.png"]),
    (256, ["icon_128x128@2x.png", "icon_256x256.png"]),
    (512, ["icon_256x256@2x.png", "icon_512x512.png"]),
    (1024, ["icon_512x512@2x.png"]),
]

/// Writes the ten standard macOS `.iconset` PNG files into `directory`.
func writeAppIconset(to directory: URL) throws {
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let master = renderMasterIconImage()
    for group in standardIconsetSizes {
        let png = encodeIconPNG(master: master, pixelSize: group.pixels)
        for name in group.names {
            try png.write(to: directory.appendingPathComponent(name), options: .atomic)
        }
    }
}

private func encodeIconPNG(master: CGImage, pixelSize: Int) -> Data {
    let image: CGImage
    if pixelSize == masterIconPixels {
        image = master
    } else {
        let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
        let ctx = makeIconBitmapContext(pixels: pixelSize, colorSpace: colorSpace)
        ctx.interpolationQuality = .high
        ctx.draw(master, in: CGRect(x: 0, y: 0, width: pixelSize, height: pixelSize))
        image = ctx.makeImage()!
    }
    return NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:])!
}

private func makeIconBitmapContext(pixels: Int, colorSpace: CGColorSpace) -> CGContext {
    CGContext(
        data: nil,
        width: pixels,
        height: pixels,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    )!
}

private func makeRoundedIconPath(in square: CGRect) -> CGPath {
    let radius = square.width * 0.225
    return CGPath(roundedRect: square, cornerWidth: radius, cornerHeight: radius, transform: nil)
}

private func renderMasterIconImage() -> CGImage {
    let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    let ctx = makeIconBitmapContext(pixels: masterIconPixels, colorSpace: colorSpace)
    let s = CGFloat(masterIconPixels)
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    ctx.interpolationQuality = .high

    let pad: CGFloat = 100
    let bodyRect = CGRect(x: pad, y: pad, width: s - 2 * pad, height: s - 2 * pad)
    let iconShape = makeRoundedIconPath(in: bodyRect)

    ctx.saveGState()
    ctx.setShadow(
        offset: CGSize(width: 0, height: -12),
        blur: 28,
        color: CGColor(srgbRed: 0, green: 0, blue: 0, alpha: 0.28)
    )
    ctx.beginTransparencyLayer(auxiliaryInfo: nil)
    ctx.addPath(iconShape)
    ctx.setFillColor(CGColor(srgbRed: 0.07, green: 0.26, blue: 0.60, alpha: 1.0))
    ctx.fillPath()

    ctx.saveGState()
    ctx.setBlendMode(.sourceAtop)
    let bgComponents: [CGFloat] = [
        0.09, 0.65, 0.93, 1.0,
        0.08, 0.39, 0.79, 1.0,
        0.06, 0.16, 0.43, 1.0,
    ]
    let bgLocations: [CGFloat] = [0.0, 0.52, 1.0]
    let bgGradient = CGGradient(colorSpace: colorSpace, colorComponents: bgComponents, locations: bgLocations, count: 3)!
    ctx.drawLinearGradient(
        bgGradient,
        start: CGPoint(x: s * 0.5, y: bodyRect.minY),
        end: CGPoint(x: s * 0.5, y: bodyRect.maxY),
        options: [.drawsBeforeStartLocation, .drawsAfterEndLocation]
    )

    let glowComponents: [CGFloat] = [
        0.45, 0.85, 1.0, 0.28,
        0.45, 0.85, 1.0, 0.0,
    ]
    let glowLocations: [CGFloat] = [0.0, 1.0]
    let glowGradient = CGGradient(colorSpace: colorSpace, colorComponents: glowComponents, locations: glowLocations, count: 2)!
    let glowCenter = CGPoint(x: s * 0.5, y: bodyRect.maxY - bodyRect.height * 0.16)
    ctx.drawRadialGradient(
        glowGradient,
        startCenter: glowCenter,
        startRadius: 0,
        endCenter: glowCenter,
        endRadius: bodyRect.width * 0.65,
        options: []
    )

    let rimInset: CGFloat = 6
    ctx.addPath(makeRoundedIconPath(in: bodyRect.insetBy(dx: rimInset, dy: rimInset)))
    ctx.setStrokeColor(CGColor(srgbRed: 1, green: 1, blue: 1, alpha: 0.26))
    ctx.setLineWidth(rimInset * 2)
    ctx.strokePath()
    ctx.restoreGState()

    let paneRect = bodyRect.insetBy(dx: bodyRect.width * 0.115, dy: bodyRect.width * 0.115)
    let paneRadius = paneRect.width * 0.155
    let panePath = CGPath(roundedRect: paneRect, cornerWidth: paneRadius, cornerHeight: paneRadius, transform: nil)

    ctx.saveGState()
    ctx.addPath(panePath)
    ctx.clip()
    let glassComponents: [CGFloat] = [
        1.0, 1.0, 1.0, 0.07,
        1.0, 1.0, 1.0, 0.18,
    ]
    let glassGradient = CGGradient(colorSpace: colorSpace, colorComponents: glassComponents, locations: glowLocations, count: 2)!
    ctx.drawLinearGradient(
        glassGradient,
        start: CGPoint(x: s * 0.5, y: paneRect.minY),
        end: CGPoint(x: s * 0.5, y: paneRect.maxY),
        options: []
    )
    ctx.restoreGState()

    ctx.addPath(panePath)
    ctx.setStrokeColor(CGColor(srgbRed: 0.80, green: 0.95, blue: 1.0, alpha: 0.52))
    ctx.setLineWidth(16)
    ctx.strokePath()

    let cx = s * 0.5
    let cy = s * 0.5
    let globeRadius = paneRect.width * 0.23
    let globeStroke: CGFloat = 26

    ctx.saveGState()
    ctx.setAlpha(0.96)
    ctx.beginTransparencyLayer(auxiliaryInfo: nil)
    ctx.setStrokeColor(CGColor(srgbRed: 1, green: 1, blue: 1, alpha: 1.0))
    ctx.setLineWidth(globeStroke)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)

    ctx.strokeEllipse(in: CGRect(x: cx - globeRadius, y: cy - globeRadius, width: globeRadius * 2, height: globeRadius * 2))
    ctx.strokeEllipse(in: CGRect(x: cx - globeRadius * 0.46, y: cy - globeRadius, width: globeRadius * 0.92, height: globeRadius * 2))

    ctx.beginPath()
    ctx.move(to: CGPoint(x: cx - globeRadius, y: cy))
    ctx.addLine(to: CGPoint(x: cx + globeRadius, y: cy))
    ctx.strokePath()

    let latOffset = globeRadius * 0.52
    let latHalfChord = sqrt(globeRadius * globeRadius - latOffset * latOffset)
    ctx.setLineWidth(20)
    for sign: CGFloat in [-1, 1] {
        let y = cy + sign * latOffset
        ctx.beginPath()
        ctx.move(to: CGPoint(x: cx - latHalfChord, y: y))
        ctx.addLine(to: CGPoint(x: cx + latHalfChord, y: y))
        ctx.strokePath()
    }

    let margin = paneRect.width * 0.105
    let arm = paneRect.width * 0.135
    ctx.setLineWidth(31)
    for (x, y, dx, dy) in [
        (paneRect.minX + margin, paneRect.maxY - margin, arm, -arm),
        (paneRect.maxX - margin, paneRect.minY + margin, -arm, arm),
    ] {
        ctx.beginPath()
        ctx.move(to: CGPoint(x: x, y: y + dy))
        ctx.addLine(to: CGPoint(x: x, y: y))
        ctx.addLine(to: CGPoint(x: x + dx, y: y))
        ctx.move(to: CGPoint(x: x, y: y))
        ctx.addLine(to: CGPoint(x: x + dx, y: y + dy))
        ctx.strokePath()
    }

    ctx.endTransparencyLayer()
    ctx.restoreGState()
    ctx.endTransparencyLayer()
    ctx.restoreGState()
    return ctx.makeImage()!
}
