// Renders sdrive's icons to PNG files: a folded-ribbon "S" (design by the project owner,
// redrawn here as vector shapes so every size stays sharp).
// usage: swift assets/icon/make_icon.swift <out-dir>
//   icon_<px>.png                       app icon (white page on stacked blue cards filling the tile, gradient S)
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
        func R(_ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat) -> NSRect { NSRect(x: x * s, y: y * s, width: w * s, height: h * s) }
        // macOS icon grid: an 824 x 824 rounded square (radius ~185) centred on the 1024 canvas.
        // Filling exactly that shape keeps macOS 26+ from putting the icon on a gray tile.
        let tile = NSBezierPath(roundedRect: R(100, 100, 824, 824), xRadius: 185 * s, yRadius: 185 * s)
        let tileShadow = NSShadow()
        tileShadow.shadowColor = rgb(0, 0, 0, 0.22)
        tileShadow.shadowBlurRadius = 20 * s
        tileShadow.shadowOffset = NSSize(width: 0, height: -8 * s)
        NSGraphicsContext.saveGraphicsState(); tileShadow.set()
        rgb(250, 251, 253).setFill(); tile.fill()
        NSGraphicsContext.restoreGraphicsState()
        NSGradient(starting: rgb(236, 240, 246), ending: rgb(255, 255, 255))!.draw(in: tile, angle: 90)
        // The tile is the page; two shorter cards behind it peek out on the right, like
        // stacked pages (colours of Synology Drive's own icon). Everything is clipped to the tile.
        NSGraphicsContext.saveGraphicsState()
        tile.addClip()
        let edgeShadow = NSShadow()
        edgeShadow.shadowColor = rgb(10, 50, 120, 0.28)
        edgeShadow.shadowBlurRadius = 16 * s
        edgeShadow.shadowOffset = NSSize(width: 5 * s, height: 0)
        func layer(_ r: NSRect, _ radius: CGFloat, _ from: NSColor, _ to: NSColor) {
            let b = NSBezierPath(roundedRect: r, xRadius: radius * s, yRadius: radius * s)
            NSGraphicsContext.saveGraphicsState(); edgeShadow.set(); from.setFill(); b.fill()
            NSGraphicsContext.restoreGraphicsState()
            NSGradient(starting: from, ending: to)!.draw(in: b, angle: 90)
        }
        // The back card bleeds off the tile's right, top and bottom edges, so the tile itself
        // never shows: the artwork fills the whole icon shape like other Dock icons.
        layer(R(560, 40, 460, 944), 70, rgb(12, 108, 233), rgb(30, 130, 245))
        layer(R(520, 150, 320, 724), 74, rgb(1, 150, 225), rgb(1, 180, 242))
        layer(R(40, 100, 730, 824), 84, rgb(238, 242, 248), rgb(255, 255, 255))
        NSGraphicsContext.restoreGraphicsState()
        // The S ribbon: teal top band, cyan middle, deep blue bottom.
        let f = Fit(r: R(190, 230, 470, 565))
        NSGradient(starting: rgb(0, 198, 191), ending: rgb(16, 219, 212))!.draw(in: f.path(topBand), angle: 0)
        NSGradient(starting: rgb(12, 207, 224), ending: rgb(1, 180, 253))!.draw(in: f.path(midBand), angle: -25)
        NSGradient(starting: rgb(0, 97, 223), ending: rgb(8, 140, 255))!.draw(in: f.path(lowBand), angle: 0)
        for (a, b) in [fold1, fold2] {
            let l = NSBezierPath()
            l.move(to: f.p(a.0, a.1)); l.line(to: f.p(b.0, b.1))
            l.lineWidth = 5 * s
            rgb(0, 50, 140, 0.18).setStroke()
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
