import AppKit

// The colour each run on the runners board is shown in, chosen so that runs
// with similar titles get similar colours and runs of different repositories
// get clearly different ones. The labs dashboard's runners page chooses
// colours the same way, as its README's "Run colors" section describes, so
// the two choose the same colours for the same runs claimed in the same
// order with the same titles, but for near-ties that floating-point rounding
// can settle differently.

/// A run's colour, as red, green and blue, two hexadecimal digits each, and
/// its generation, which says how its circle is drawn.
struct RunColour: Hashable {
    var rgb: Int
    var generation: Int

    var cgColor: CGColor {
        CGColor(srgbRed: CGFloat(rgb >> 16 & 0xff) / 255, green: CGFloat(rgb >> 8 & 0xff) / 255,
                blue: CGFloat(rgb & 0xff) / 255, alpha: 1)
    }

    /// Black or white, whichever contrasts more with this colour, for a mark
    /// drawn on a circle of it.
    var ink: CGColor {
        let channel = { (shift: Int) in RunColours.decode(Double(rgb >> shift & 0xff) / 255) }
        return 0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0) > 0.179
            ? CGColor(gray: 0, alpha: 1) : CGColor(gray: 1, alpha: 1)
    }
}

/// Which colour, and which generation, each run on the board holds. A
/// generation is a copy of the palette drawn with a different pattern. A run
/// that is claimed takes the free colour that best fits the runs already on
/// the board, from the lowest generation with a free colour, and keeps it
/// until it is released. Generations 3 and later are drawn alike, so two
/// runs can look the same only once more than 136 have held colours at the
/// same time.
struct RunColours {
    /// The palette for a dark board: 32 colours spread round the OKLCh hue
    /// circle, then white and a grey. Every colour has at least 3:1 contrast
    /// against the labs dashboard's dark board, #16181d, and they are spread
    /// as far apart as their generator could for small marks. Ties go to the
    /// lowest index.
    static let dark = [
        0xff2000, 0x606a00, 0x00ff00, 0x00ffbf, 0x0095ff, 0x8a0bff, 0xff75ca, 0xbf7595,
        0xffaa00, 0xdfea00, 0x008000, 0x007560, 0x95caff, 0x0055ff, 0xff00ff, 0xffb5ca,
        0xff8055, 0xb5aa0b, 0x2bbf00, 0x60f4ff, 0x006a9f, 0xbf9fff, 0xb52b8a, 0xff0075,
        0x9f6000, 0xffdf80, 0xaadf80, 0x00bf95, 0x20aabf, 0x7555aa, 0xbf60ff, 0xbf3535,
        0xffffff, 0x898989,
    ]

    /// The palette for a light board, made as `dark` is against white, ending
    /// with black and a grey. One colour, 0xaa9500, has 2.9965:1 contrast.
    static let light = [
        0xff5500, 0x759f00, 0x355500, 0x409fb5, 0x0b60ff, 0x354a80, 0xff35ea, 0x9f0b55,
        0xbf8060, 0x806000, 0x00aa60, 0x006a55, 0x4a8aff, 0xaa00ff, 0xea4a9f, 0xff004a,
        0x753520, 0xaa9500, 0x00aa00, 0x0b758a, 0x0b40aa, 0xb575f4, 0x9f15aa, 0xd55555,
        0xd57500, 0x758a4a, 0x007500, 0x009f8a, 0x4080bf, 0x0020df, 0x9f6095, 0x9f0000,
        0x000000, 0x828282,
    ]

    let palette: [Int]
    private let lab: [[Double]]
    private let hues: [Double?]
    private let scale: Double
    /// Each run held, in the order they were claimed.
    private var held: [(id: String, title: String, words: [[Unicode.Scalar]], index: Int, generation: Int)] = []

    init(palette: [Int]) {
        self.palette = palette
        let linear = palette.map { rgb in [16, 8, 0].map { Self.decode(Double(rgb >> $0 & 0xff) / 255) } }
        let lab = linear.map(Self.lab)
        self.lab = lab
        hues = linear.map(Self.hue)
        let distances = lab.indices.flatMap { i in lab[(i + 1)...].map { Self.distance(lab[i], $0) } }.sorted()
        scale = distances[distances.count / 2]
    }

    /// The colour of run `id`, titled `title`, claiming one for it if it holds
    /// none.
    @discardableResult
    mutating func claim(_ id: String, title: String) -> RunColour {
        if let colour = self[id] {
            return colour
        }
        let words = Self.words(title)
        let own = Self.ownColour(title)
        let n = palette.count
        let others = held.map { (hue: hues[$0.index], shared: Self.shared(words, $0.words)) }
        let taken = Set(held.map { $0.generation * n + $0.index })
        var generation = 0
        while palette.indices.allSatisfy({ taken.contains(generation * n + $0) }) {
            generation += 1
        }
        var best = -1
        var bestCost = Double.infinity
        for i in palette.indices where !taken.contains(generation * n + i) {
            var cost = 0.03 * pow(Self.distance(lab[i], own) / scale, 2)
            for other in others {
                let error = (Self.hueDifference(hues[i], other.hue) - 90 * pow(0.5, Double(other.shared))) / 180
                if error < 0 || other.shared > 0 {
                    cost += error * error
                }
            }
            if cost < bestCost {
                bestCost = cost
                best = i
            }
        }
        held.append((id, title, words, best, generation))
        return colour(id)
    }

    /// Releases the colours of runs not in `runs`, and claims colours for
    /// the new ones, in the order GitHub numbered them, so that the oldest
    /// claims first.
    mutating func update(for runs: [RunnerBoard.Run]) {
        let present = Set(runs.map(\.id))
        held.removeAll { !present.contains($0.id) }
        let fresh = runs.filter { self[$0.id] == nil }.sorted { ($0.id.count, $0.id) < ($1.id.count, $1.id) }
        for run in fresh {
            claim(run.id, title: run.title)
        }
    }

    /// The colour run `id` holds, if it holds one.
    subscript(id: String) -> RunColour? {
        held.first { $0.id == id }.map { RunColour(rgb: palette[$0.index], generation: $0.generation) }
    }

    /// The colour of run `id`, which must hold one.
    func colour(_ id: String) -> RunColour {
        guard let colour = self[id] else {
            fatalError("run \(id) has no colour")
        }
        return colour
    }

    /// A colour, as CIELAB, worked out from `title` alone, which breaks ties
    /// between colours that fit the board equally well and keeps a title's
    /// colour much the same from one day to the next. Every step matches the
    /// dashboard's `RunColors.ownColor()`.
    static func ownColour(_ title: String) -> [Double] {
        func mix(_ x: UInt32) -> UInt32 {
            var x = (x ^ (x >> 16)) &* 0x7feb_352d
            x = (x ^ (x >> 15)) &* 0x846c_a68b
            return x ^ (x >> 16)
        }
        var hash: UInt32 = 0x811c_9dc5
        var hue = 360.0 / 26 * Double((title.unicodeScalars.first?.value ?? 0) % 26)
        var l = 0.0
        for (k, word) in words(title).enumerated() {
            for scalar in word + [" "] {
                hash = (hash ^ scalar.value) &* 0x0100_0193
            }
            let a = mix(hash)
            let b = mix(a ^ 0x9e37_79b9)
            let dh = Double(a) / 2_147_483_648 - 1
            let dl = Double(b) / 2_147_483_648 - 1
            if k == 0 {
                hue += 0.4 * (360.0 / 26) * dh
                l = dl
            } else {
                hue += 50 * dh * pow(0.7, Double(k - 1))
                l += dl * pow(0.7, Double(k - 1))
            }
        }
        let folded = (((l + 1) / 2).truncatingRemainder(dividingBy: 2) + 2).truncatingRemainder(dividingBy: 2)
        let lightness = 0.5 + 0.35 * (folded <= 1 ? folded : 2 - folded)
        let angle = (hue.truncatingRemainder(dividingBy: 360) + 360).truncatingRemainder(dividingBy: 360) * .pi / 180
        // OKLCh to linear sRGB, with the chroma reduced until the colour fits.
        func linear(_ chroma: Double) -> [Double] {
            let a = chroma * cos(angle), b = chroma * sin(angle)
            let l = pow(lightness + 0.3963377774 * a + 0.2158037573 * b, 3)
            let m = pow(lightness - 0.1055613458 * a - 0.0638541728 * b, 3)
            let s = pow(lightness - 0.0894841775 * a - 1.2914855480 * b, 3)
            return [4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
                    -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
                    -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s]
        }
        func fits(_ chroma: Double) -> Bool { linear(chroma).allSatisfy { $0 >= 0 && $0 <= 1 } }
        var chroma = 0.12
        if !fits(chroma) {
            var low = 0.0, high = chroma
            for _ in 0..<20 {
                let middle = (low + high) / 2
                if fits(middle) { low = middle } else { high = middle }
            }
            chroma = low
        }
        return lab(linear(chroma).map { min(1, max(0, $0)) })
    }

    /// The words of a title: what lies between runs of whitespace, as
    /// JavaScript's `\s` has it, which, unlike Unicode's whitespace, takes in
    /// U+FEFF and leaves out U+0085.
    static func words(_ title: String) -> [[Unicode.Scalar]] {
        title.unicodeScalars.split { ($0.properties.isWhitespace && $0 != "\u{85}") || $0 == "\u{FEFF}" }.map(Array.init)
    }

    /// An sRGB channel as linear light.
    fileprivate static func decode(_ v: Double) -> Double {
        v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
    }

    /// Linear sRGB as CIELAB, with the D65 white point.
    private static func lab(_ rgb: [Double]) -> [Double] {
        let (r, g, b) = (rgb[0], rgb[1], rgb[2])
        let x = (0.4124564 * r + 0.3575761 * g + 0.1804375 * b) / 0.95047
        let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b
        let z = (0.0193339 * r + 0.1191920 * g + 0.9503041 * b) / 1.08883
        func f(_ t: Double) -> Double { t > 216.0 / 24389 ? cbrt(t) : (24389.0 / 27 * t + 16) / 116 }
        return [116 * f(y) - 16, 500 * (f(x) - f(y)), 200 * (f(y) - f(z))]
    }

    /// The OKLCh hue of linear sRGB in degrees, or `nil` for a neutral colour.
    private static func hue(_ rgb: [Double]) -> Double? {
        let (r, g, b) = (rgb[0], rgb[1], rgb[2])
        let l = cbrt(0.4122214708 * r + 0.5363015887 * g + 0.0514459929 * b)
        let m = cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b)
        let s = cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b)
        let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s
        let bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s
        return (a * a + bb * bb).squareRoot() < 0.02 ? nil : (atan2(bb, a) * 180 / .pi + 360).truncatingRemainder(dividingBy: 360)
    }

    /// The angle between two hues, the neutral colours counting as one hue as
    /// far as can be from every other.
    private static func hueDifference(_ a: Double?, _ b: Double?) -> Double {
        guard let a, let b else { return a == nil && b == nil ? 0 : 180 }
        let d = abs(a - b).truncatingRemainder(dividingBy: 360)
        return d > 180 ? 360 - d : d
    }

    /// How different two CIELAB colours look on a 12-pixel circle, as Stone,
    /// Szafir and Setlur's "An Engineering Model for Color Difference as a
    /// Function of Size" (2014) has it: half of viewers notice a difference
    /// of 1.
    private static func distance(_ p: [Double], _ q: [Double]) -> Double {
        let degrees = 12 * 0.0213
        let dl = (p[0] - q[0]) / ((10.16 + 1.5 / degrees) / 2)
        let da = (p[1] - q[1]) / ((10.68 + 3.08 / degrees) / 2)
        let db = (p[2] - q[2]) / ((10.7 + 5.74 / degrees) / 2)
        return (dl * dl + da * da + db * db).squareRoot()
    }

    /// How many leading words `a` and `b` share.
    private static func shared(_ a: [[Unicode.Scalar]], _ b: [[Unicode.Scalar]]) -> Int {
        zip(a, b).prefix { $0 == $1 }.count
    }
}

/// The outline of a circle of `generation` filling `rect`, with y down, to
/// fill by the nonzero winding rule. Generation 0 is a plain disc.
/// Generation 1 is a ring, with a hole half as wide as the circle.
/// Generation 2 is the left half of the disc, and generation 3 and later its
/// top-left and bottom-right quarters, each with a ring `ring` wide round the
/// whole circle, so that it still reads as one circle.
func runCirclePath(in rect: CGRect, generation: Int, ring: CGFloat) -> CGPath {
    let path = CGMutablePath()
    let centre = CGPoint(x: rect.midX, y: rect.midY)
    let r = rect.width / 2
    func circle(_ radius: CGFloat, backwards: Bool) {
        path.move(to: CGPoint(x: centre.x + radius, y: centre.y))
        path.addArc(center: centre, radius: radius, startAngle: backwards ? 2 * .pi : 0,
                    endAngle: backwards ? 0 : 2 * .pi, clockwise: backwards)
    }
    func sector(from start: CGFloat) {
        path.move(to: centre)
        path.addArc(center: centre, radius: r, startAngle: start,
                    endAngle: start + (generation == 2 ? .pi : .pi / 2), clockwise: false)
        path.closeSubpath()
    }
    circle(r, backwards: false)
    if generation == 1 {
        circle(r / 2, backwards: true)
    } else if generation >= 2 {
        circle(r - ring, backwards: true)
        sector(from: generation == 2 ? .pi / 2 : .pi)
        if generation >= 3 {
            sector(from: 0)
        }
    }
    return path
}

@MainActor private var circleImages: [Int: [RunColour: CGImage]] = [:]

/// A circle of `colour`, as `runCirclePath` draws it, to be shown `diameter`
/// points across, with a ring a tenth as wide, or a point, but at most a
/// quarter as wide.
@MainActor func runCircleImage(_ colour: RunColour, diameter: CGFloat) -> CGImage {
    // The ring's share of the width, to the nearest twentieth, keys the
    // images, so that they are few: those of generations 0 and 1, which have
    // no ring, share one. Generations 3 and later are drawn alike.
    let ring = colour.generation < 2 ? 0 : Int((min(max(0.1, 1 / diameter), 0.25) * 20).rounded())
    let colour = RunColour(rgb: colour.rgb, generation: min(colour.generation, 3))
    if let image = circleImages[ring]?[colour] {
        return image
    }
    let pixels = 96
    let context = CGContext(data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0,
                            space: CGColorSpace(name: CGColorSpace.sRGB)!,
                            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    context.translateBy(x: 0, y: CGFloat(pixels))
    context.scaleBy(x: 1, y: -1)
    let across = CGFloat(pixels)
    context.addPath(runCirclePath(in: CGRect(x: 0, y: 0, width: across, height: across), generation: colour.generation,
                                  ring: across * CGFloat(ring) / 20))
    context.setFillColor(colour.cgColor)
    context.fillPath(using: .winding)
    let image = context.makeImage()!
    circleImages[ring, default: [:]][colour] = image
    return image
}

/// Makes `layer` a circle `diameter` across in `colour`, drawn with its
/// generation's pattern, with what is under the layer showing through the
/// pattern's holes. Its corners are rounded to match, for the outline of a
/// job leaving.
@MainActor func paintRunCircle(_ layer: CALayer, _ colour: RunColour, diameter: CGFloat) {
    if layer.cornerRadius != diameter / 2 {
        layer.cornerRadius = diameter / 2
    }
    // Shrunk smoothly from the image's size to the circle's.
    layer.minificationFilter = .trilinear
    // A new image shows at once, while a change of size goes on animating.
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    layer.contents = runCircleImage(colour, diameter: diameter)
    CATransaction.commit()
}
