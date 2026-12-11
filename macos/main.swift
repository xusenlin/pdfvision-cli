import AppKit
import CoreGraphics
import Foundation
import ImageIO
import PDFKit
import UniformTypeIdentifiers
import Vision

let VERSION = "0.1.0"

let HELP = """
pdfvision - Native PDF rendering & OCR CLI (macOS PDFKit + Vision / Windows WinRT)

USAGE:
    pdfvision info <file.pdf>
    pdfvision render <file.pdf> --page <N> -o <out.png> [--dpi <150>] [--crop <x,y,w,h>]
    pdfvision ocr <file.(pdf|png|jpg|...)> [--page <N>] [--dpi <200>] [--crop <x,y,w,h>] [--lang <zh-Hans,en-US>] [--json]

OPTIONS:
    --page <N>           1-based PDF page number (default: 1)
    --dpi <N>            Render DPI (default: 150 for render, 200 for ocr; max: 600)
    --crop <x,y,w,h>     Normalized top-left crop region in [0,1], e.g. 0.65,0.75,0.35,0.25
    -o, --output <file>  Output PNG file path (required for render)
    --lang <codes>       Comma-separated OCR languages (default: zh-Hans,en-US)
    --json               Output structured JSON for ocr
    -V, --version        Print version
    -h, --help           Print help
"""

struct CropRect {
    let x: Double
    let y: Double
    let w: Double
    let h: Double
}

func fail(_ message: String, code: Int32 = 1) -> Never {
    fputs("error: \(message)\n", stderr)
    exit(code)
}

func printJSON(_ obj: Any) {
    do {
        let data = try JSONSerialization.data(withJSONObject: obj, options: [.sortedKeys])
        if let str = String(data: data, encoding: .utf8) {
            print(str)
        }
    } catch {
        fail("json encode failed: \(error.localizedDescription)")
    }
}

func parseCrop(_ raw: String) -> CropRect {
    let parts = raw.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }
    guard parts.count == 4,
          let x = Double(parts[0]),
          let y = Double(parts[1]),
          let w = Double(parts[2]),
          let h = Double(parts[3]),
          x >= 0, y >= 0, w > 0, h > 0, x < 1, y < 1 else {
        fail("invalid --crop value '\(raw)', expected x,y,w,h in [0,1]")
    }
    let clampedW = min(w, 1.0 - x)
    let clampedH = min(h, 1.0 - y)
    return CropRect(x: x, y: y, w: clampedW, h: clampedH)
}

func openPDF(_ path: String) -> PDFDocument {
    let url = URL(fileURLWithPath: path)
    guard FileManager.default.fileExists(atPath: path) else {
        fail("file not found: \(path)")
    }
    guard let doc = PDFDocument(url: url) else {
        fail("failed to open PDF: \(path)")
    }
    return doc
}

func renderPDFPageToCGImage(doc: PDFDocument, pageIndex: Int, dpi: Double, crop: CropRect?) -> CGImage {
    guard pageIndex >= 0 && pageIndex < doc.pageCount,
          let page = doc.page(at: pageIndex) else {
        fail("page \(pageIndex + 1) out of range (1..\(doc.pageCount))")
    }
    let mediaBox = page.bounds(for: .mediaBox)
    let pageW = Double(mediaBox.width)
    let pageH = Double(mediaBox.height)
    guard pageW > 0 && pageH > 0 else {
        fail("invalid PDF page dimensions")
    }

    let scale = max(36.0, min(dpi, 600.0)) / 72.0
    let region = crop ?? CropRect(x: 0, y: 0, w: 1, h: 1)

    // Cap output dimensions to avoid OOM on gigantic A0 sheets at extreme DPI.
    let maxSide = 8192.0
    var targetW = pageW * region.w * scale
    var targetH = pageH * region.h * scale
    var effectiveScale = scale
    let longest = max(targetW, targetH)
    if longest > maxSide {
        let ratio = maxSide / longest
        effectiveScale *= ratio
        targetW *= ratio
        targetH *= ratio
    }

    let pixelW = max(1, Int(targetW.rounded()))
    let pixelH = max(1, Int(targetH.rounded()))

    let colorSpace = CGColorSpaceCreateDeviceRGB()
    guard let ctx = CGContext(
        data: nil,
        width: pixelW,
        height: pixelH,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fail("failed to allocate graphics context (\(pixelW)x\(pixelH))")
    }

    ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    ctx.fill(CGRect(x: 0, y: 0, width: pixelW, height: pixelH))
    ctx.interpolationQuality = .high

    // Convert normalized top-left crop (x, y, w, h) into PDF bottom-left coordinates.
    let pdfCropX = Double(mediaBox.minX) + region.x * pageW
    let pdfCropY = Double(mediaBox.minY) + (1.0 - region.y - region.h) * pageH

    ctx.scaleBy(x: effectiveScale, y: effectiveScale)
    ctx.translateBy(x: -pdfCropX, y: -pdfCropY)
    page.draw(with: .mediaBox, to: ctx)

    guard let cgImage = ctx.makeImage() else {
        fail("failed to render PDF page to image")
    }
    return cgImage
}

func savePNG(_ image: CGImage, to path: String) {
    let url = URL(fileURLWithPath: path)
    let dir = url.deletingLastPathComponent()
    if !dir.path.isEmpty {
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    }
    guard let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil) else {
        fail("failed to create PNG destination: \(path)")
    }
    CGImageDestinationAddImage(dest, image, nil)
    guard CGImageDestinationFinalize(dest) else {
        fail("failed to write PNG: \(path)")
    }
}

func loadImageFile(_ path: String, crop: CropRect?) -> CGImage {
    let url = URL(fileURLWithPath: path)
    guard let src = CGImageSourceCreateWithURL(url as CFURL, nil),
          let full = CGImageSourceCreateImageAtIndex(src, 0, nil) else {
        fail("failed to decode image: \(path)")
    }
    guard let crop = crop else { return full }
    let w = Double(full.width)
    let h = Double(full.height)
    let rect = CGRect(
        x: (crop.x * w).rounded(.down),
        y: (crop.y * h).rounded(.down),
        width: max(1, (crop.w * w).rounded()),
        height: max(1, (crop.h * h).rounded())
    )
    guard let cropped = full.cropping(to: rect) else {
        fail("failed to crop image")
    }
    return cropped
}

func recognizeText(in cgImage: CGImage, languages: [String]) -> [(text: String, confidence: Float)] {
    var results: [(String, Float)] = []
    var ocrError: Error?

    let request = VNRecognizeTextRequest { req, err in
        if let err = err {
            ocrError = err
            return
        }
        guard let observations = req.results as? [VNRecognizedTextObservation] else { return }
        for obs in observations {
            if let top = obs.topCandidates(1).first {
                results.append((top.string, top.confidence))
            }
        }
    }
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = true
    if !languages.isEmpty {
        request.recognitionLanguages = languages
    }

    let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
    do {
        try handler.perform([request])
    } catch {
        fail("Vision OCR failed: \(error.localizedDescription)")
    }
    if let err = ocrError {
        fail("Vision OCR error: \(err.localizedDescription)")
    }
    return results
}

func cmdInfo(_ args: [String]) {
    guard let path = args.first else {
        fail("usage: pdfvision info <file.pdf>")
    }
    let doc = openPDF(path)
    var pages: [[String: Any]] = []
    for i in 0..<doc.pageCount {
        guard let page = doc.page(at: i) else { continue }
        let box = page.bounds(for: .mediaBox)
        let wPt = Double(box.width)
        let hPt = Double(box.height)
        let wMm = (wPt * 25.4 / 72.0 * 10.0).rounded() / 10.0
        let hMm = (hPt * 25.4 / 72.0 * 10.0).rounded() / 10.0
        pages.append([
            "page": i + 1,
            "widthPt": (wPt * 10.0).rounded() / 10.0,
            "heightPt": (hPt * 10.0).rounded() / 10.0,
            "widthMm": wMm,
            "heightMm": hMm,
            "orientation": wPt >= hPt ? "landscape" : "portrait",
        ])
    }
    printJSON([
        "ok": true,
        "path": path,
        "pageCount": doc.pageCount,
        "pages": pages,
    ])
}

func cmdRender(_ args: [String]) {
    var input: String?
    var output: String?
    var page = 1
    var dpi = 150.0
    var crop: CropRect?

    var i = 0
    while i < args.count {
        let a = args[i]
        switch a {
        case "--page":
            i += 1
            guard i < args.count, let v = Int(args[i]), v >= 1 else { fail("invalid --page") }
            page = v
        case "--dpi":
            i += 1
            guard i < args.count, let v = Double(args[i]), v > 0 else { fail("invalid --dpi") }
            dpi = v
        case "--crop":
            i += 1
            guard i < args.count else { fail("missing --crop value") }
            crop = parseCrop(args[i])
        case "-o", "--output":
            i += 1
            guard i < args.count else { fail("missing --output value") }
            output = args[i]
        default:
            if a.hasPrefix("--page=") {
                guard let v = Int(String(a.dropFirst("--page=".count))), v >= 1 else { fail("invalid --page") }
                page = v
            } else if a.hasPrefix("--dpi=") {
                guard let v = Double(String(a.dropFirst("--dpi=".count))), v > 0 else { fail("invalid --dpi") }
                dpi = v
            } else if a.hasPrefix("--crop=") {
                crop = parseCrop(String(a.dropFirst("--crop=".count)))
            } else if a.hasPrefix("--output=") {
                output = String(a.dropFirst("--output=".count))
            } else if a.hasPrefix("-") {
                fail("unknown flag: \(a)")
            } else {
                input = a
            }
        }
        i += 1
    }

    guard let inputPath = input else { fail("missing input PDF path") }
    guard let outPath = output else { fail("missing --output <out.png>") }

    let doc = openPDF(inputPath)
    let img = renderPDFPageToCGImage(doc: doc, pageIndex: page - 1, dpi: dpi, crop: crop)
    savePNG(img, to: outPath)

    printJSON([
        "ok": true,
        "page": page,
        "pageCount": doc.pageCount,
        "dpi": dpi,
        "width": img.width,
        "height": img.height,
        "output": outPath,
    ])
}

func cmdOCR(_ args: [String]) {
    var input: String?
    var page = 1
    var dpi = 200.0
    var crop: CropRect?
    var langs = ["zh-Hans", "en-US"]
    var asJSON = false

    var i = 0
    while i < args.count {
        let a = args[i]
        switch a {
        case "--page":
            i += 1
            guard i < args.count, let v = Int(args[i]), v >= 1 else { fail("invalid --page") }
            page = v
        case "--dpi":
            i += 1
            guard i < args.count, let v = Double(args[i]), v > 0 else { fail("invalid --dpi") }
            dpi = v
        case "--crop":
            i += 1
            guard i < args.count else { fail("missing --crop value") }
            crop = parseCrop(args[i])
        case "--lang":
            i += 1
            guard i < args.count else { fail("missing --lang value") }
            langs = args[i].split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        case "--json":
            asJSON = true
        default:
            if a.hasPrefix("--page=") {
                guard let v = Int(String(a.dropFirst("--page=".count))), v >= 1 else { fail("invalid --page") }
                page = v
            } else if a.hasPrefix("--dpi=") {
                guard let v = Double(String(a.dropFirst("--dpi=".count))), v > 0 else { fail("invalid --dpi") }
                dpi = v
            } else if a.hasPrefix("--crop=") {
                crop = parseCrop(String(a.dropFirst("--crop=".count)))
            } else if a.hasPrefix("--lang=") {
                langs = String(a.dropFirst("--lang=".count)).split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
            } else if a.hasPrefix("-") {
                fail("unknown flag: \(a)")
            } else {
                input = a
            }
        }
        i += 1
    }

    guard let inputPath = input else { fail("missing input file path") }
    let isPDF = inputPath.lowercased().hasSuffix(".pdf")
    let cgImage: CGImage
    if isPDF {
        let doc = openPDF(inputPath)
        cgImage = renderPDFPageToCGImage(doc: doc, pageIndex: page - 1, dpi: dpi, crop: crop)
    } else {
        cgImage = loadImageFile(inputPath, crop: crop)
    }

    let lines = recognizeText(in: cgImage, languages: langs)
    if asJSON {
        let lineObjs = lines.map { ["text": $0.text, "confidence": Double(($0.confidence * 1000).rounded() / 1000)] }
        printJSON([
            "ok": true,
            "path": inputPath,
            "lineCount": lines.count,
            "text": lines.map { $0.text }.joined(separator: "\n"),
            "lines": lineObjs,
        ])
    } else {
        print(lines.map { $0.text }.joined(separator: "\n"))
    }
}

let allArgs = Array(CommandLine.arguments.dropFirst())
if allArgs.isEmpty {
    print(HELP)
    exit(0)
}

switch allArgs[0] {
case "-h", "--help", "help":
    print(HELP)
case "-V", "--version", "version":
    print("pdfvision \(VERSION)")
case "info":
    cmdInfo(Array(allArgs.dropFirst()))
case "render":
    cmdRender(Array(allArgs.dropFirst()))
case "ocr":
    cmdOCR(Array(allArgs.dropFirst()))
default:
    fail("unknown subcommand '\(allArgs[0])'. Run `pdfvision --help` for usage.", code: 2)
}
