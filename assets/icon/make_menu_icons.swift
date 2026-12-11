// Renders menu-bar menu icons (black on transparent, used as macOS template images) from the
// Phosphor icon font (MIT, https://phosphoricons.com), the same set the app's window uses.
// usage: swift assets/icon/make_menu_icons.swift <Phosphor.ttf> <out-dir>
import AppKit
import CoreText

let ttf = URL(fileURLWithPath: CommandLine.arguments[1])
let out = CommandLine.arguments[2]
let descs = CTFontManagerCreateFontDescriptorsFromURL(ttf as CFURL) as! [CTFontDescriptor]
let icons: [(String, UInt32)] = [
    ("down", 0xE03E), ("up", 0xE08E), ("move", 0xE0A0), ("trash", 0xE4A6), ("conflict", 0xE4E0),
    ("folder-new", 0xE258), ("history", 0xE1A0), ("sync", 0xE094), ("pause", 0xE39E), ("play", 0xE3D0),
    ("folder", 0xE256), ("app", 0xE5DA), ("quit", 0xE3DA),
]
let px = 32 // 16 pt @2x
for (name, cp) in icons {
    let font = CTFontCreateWithFontDescriptor(descs[0], CGFloat(px) * 0.92, nil)
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
                               samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                               bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    let g = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = g
    let ctx = g.cgContext
    var chars = [UniChar](String(UnicodeScalar(cp)!).utf16)
    var glyphs = [CGGlyph](repeating: 0, count: chars.count)
    CTFontGetGlyphsForCharacters(font, &chars, &glyphs, chars.count)
    let box = CTFontGetBoundingRectsForGlyphs(font, .default, glyphs, nil, 1)
    var pos = CGPoint(x: (CGFloat(px) - box.width) / 2 - box.minX, y: (CGFloat(px) - box.height) / 2 - box.minY)
    ctx.setFillColor(NSColor.black.cgColor)
    CTFontDrawGlyphs(font, glyphs, &pos, 1, ctx)
    NSGraphicsContext.restoreGraphicsState()
    try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: "\(out)/\(name).png"))
}
