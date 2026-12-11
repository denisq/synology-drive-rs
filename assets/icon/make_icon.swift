// Renders sdrive's icons to PNG files: a folded-ribbon "S" (design by the project owner,
// redrawn here as vector shapes so every size stays sharp).
// usage: swift assets/icon/make_icon.swift <out-dir>
//   icon_<px>.png                       app icon (white card on stacked teal/blue cards, gradient S)
//   tray.png / tray@2x.png              menu-bar template icon (black S on transparent)
//   tray-alert.png / tray-alert@2x.png  the same with an alert dot
import AppKit

func bitmap(_ w: Int, _ h: Int, _ draw: () -> Void) -> Data {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: w, pixelsHigh: h, bitsPerSample: 8,
                               samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                               bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    NSGraphicsContext.current?.imageInterpolation = .high
    draw()
    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])!
}

func rgb(_ r: Int, _ g: Int, _ b: Int, _ a: CGFloat = 1) -> NSColor {
    NSColor(calibratedRed: CGFloat(r) / 255, green: CGFloat(g) / 255, blue: CGFloat(b) / 255, alpha: a)
}

// The S in design units: x 400...850, y 375...880, y pointing down. Three bands meet at two folds.
let topBand: [(CGFloat, CGFloat)] = [(400, 468), (522, 375), (765, 375), (850, 465), (815, 500), (540, 500), (520, 514), (400, 596)]
let midBand: [(CGFloat, CGFloat)] = [(520, 514), (850, 660), (722, 742), (400, 596)]
let lowBand: [(CGFloat, CGFloat)] = [(850, 660), (850, 784), (732, 880), (498, 880), (406, 787), (450, 748), (715, 748), (722, 742)]
let fold1 = ((400.0, 596.0), (520.0, 514.0))
let fold2 = ((722.0, 742.0), (850.0, 660.0))

/// Maps design units into `r` (keeping the S's aspect ratio, centred), flipping y.
struct Fit {
    let r: NSRect
    var k: CGFloat { min(r.width / 450, r.height / 505) }
    func p(_ x: CGFloat, _ y: CGFloat) -> NSPoint {
        let ox = r.midX - 225 * k, oy = r.midY + 252.5 * k
        return NSPoint(x: ox + (x - 400) * k, y: oy - (y - 375) * k)
    }
    func path(_ pts: [(CGFloat, CGFloat)]) -> NSBezierPath {
        let b = NSBezierPath()
        b.move(to: p(pts[0].0, pts[0].1))
        for q in pts.dropFirst() { b.line(to: p(q.0, q.1)) }
        b.close()
        b.lineJoinStyle = .round
        return b
    }
}

func appIcon(_ size: CGFloat) -> Data {
    bitmap(Int(size), Int(size)) {
        let s = size / 1024.0
        func card(_ rect: NSRect, angle: CGFloat, radius: CGFloat, _ fill: (NSBezierPath) -> Void) {
            let t = NSAffineTransform()
            t.translateX(by: rect.midX * s, yBy: rect.midY * s)
            t.rotate(byDegrees: angle)
            t.translateX(by: -rect.midX * s, yBy: -rect.midY * s)
            let b = NSBezierPath(roundedRect: NSRect(x: rect.minX * s, y: rect.minY * s, width: rect.width * s, height: rect.height * s),
                                 xRadius: radius * s, yRadius: radius * s)
            b.transform(using: t as AffineTransform)
            fill(b)
        }
        let shadow = NSShadow()
        shadow.shadowColor = rgb(20, 40, 90, 0.28)
        shadow.shadowBlurRadius = 34 * s
        shadow.shadowOffset = NSSize(width: 0, height: -14 * s)
        // Back cards: blue, then teal.
        card(NSRect(x: 250, y: 190, width: 600, height: 660), angle: -8, radius: 80) { b in
            NSGraphicsContext.saveGraphicsState(); shadow.set()
            rgb(16, 110, 240).setFill(); b.fill()
            NSGraphicsContext.restoreGraphicsState()
            NSGradient(starting: rgb(10, 92, 235), ending: rgb(40, 150, 250))!.draw(in: b, angle: 90)
        }
        card(NSRect(x: 215, y: 185, width: 600, height: 670), angle: -6, radius: 80) { b in
            NSGradient(starting: rgb(10, 170, 220), ending: rgb(40, 230, 215))!.draw(in: b, angle: 90)
        }
        // Front card: white.
        card(NSRect(x: 130, y: 170, width: 640, height: 690), angle: -3, radius: 90) { b in
            NSGraphicsContext.saveGraphicsState(); shadow.set()
            rgb(244, 247, 252).setFill(); b.fill()
            NSGraphicsContext.restoreGraphicsState()
            NSGradient(starting: rgb(232, 238, 247), ending: rgb(252, 253, 255))!.draw(in: b, angle: 90)
        }
        // The S, as a folded ribbon: light top band, darker middle band, deep blue bottom band.
        let f = Fit(r: NSRect(x: 225 * s, y: 255 * s, width: 450 * s, height: 515 * s))
        NSGradient(starting: rgb(28, 214, 240), ending: rgb(40, 240, 235))!.draw(in: f.path(topBand), angle: 0)
        NSGradient(colors: [rgb(14, 120, 235), rgb(24, 170, 245), rgb(14, 120, 235)])!.draw(in: f.path(midBand), angle: -25)
        NSGradient(starting: rgb(10, 86, 235), ending: rgb(22, 150, 245))!.draw(in: f.path(lowBand), angle: 0)
        // Soft shadow under each fold.
        for (a, b) in [fold1, fold2] {
            let l = NSBezierPath()
            l.move(to: f.p(a.0, a.1)); l.line(to: f.p(b.0, b.1))
            l.lineWidth = 6 * s
            rgb(0, 40, 120, 0.25).setStroke()
            l.stroke()
        }
    }
}

func trayIcon(px: Int, alert: Bool) -> Data {
    bitmap(px, px) {
        let s = CGFloat(px) / 18.0
        // System glyphs are ~14 pt tall and mostly strokes; a solid S at 12.5 pt reads the same size.
        let f = Fit(r: NSRect(x: 3.5 * s, y: 2.75 * s, width: 11 * s, height: 12.5 * s))
        NSColor.black.setFill()
        for band in [topBand, midBand, lowBand] { f.path(band).fill() }
        // Thin cuts along the folds keep the ribbon readable at 18 pt.
        NSGraphicsContext.current?.compositingOperation = .clear
        for (a, b) in [fold1, fold2] {
            let l = NSBezierPath()
            l.move(to: f.p(a.0, a.1)); l.line(to: f.p(b.0, b.1))
            l.lineWidth = 0.6 * s
            l.stroke()
        }
        if alert {
            NSBezierPath(ovalIn: NSRect(x: 11.2 * s, y: 0.0, width: 6.8 * s, height: 6.8 * s)).fill()
            NSGraphicsContext.current?.compositingOperation = .sourceOver
            NSBezierPath(ovalIn: NSRect(x: 12.2 * s, y: 1.0 * s, width: 4.8 * s, height: 4.8 * s)).fill()
        }
        NSGraphicsContext.current?.compositingOperation = .sourceOver
    }
}

let out = CommandLine.arguments[1]
for px in [16, 32, 64, 128, 256, 512, 1024] {
    try! appIcon(CGFloat(px)).write(to: URL(fileURLWithPath: "\(out)/icon_\(px).png"))
}
try! trayIcon(px: 18, alert: false).write(to: URL(fileURLWithPath: "\(out)/tray.png"))
try! trayIcon(px: 36, alert: false).write(to: URL(fileURLWithPath: "\(out)/tray@2x.png"))
try! trayIcon(px: 18, alert: true).write(to: URL(fileURLWithPath: "\(out)/tray-alert.png"))
try! trayIcon(px: 36, alert: true).write(to: URL(fileURLWithPath: "\(out)/tray-alert@2x.png"))
