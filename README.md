# pdfvision-cli

Ultra-lightweight native PDF rendering & OCR CLI using OS built-in frameworks (**< 0.5 MB**, zero bundled ML models):

- **macOS (`darwin-arm64`)**: Swift + `PDFKit` + Apple `Vision` (`VNRecognizeTextRequest`)
- **Windows (`windows-amd64`)**: Rust + WinRT (`Windows.Data.Pdf` + `Windows.Media.Ocr`)

Designed for AI agents reading engineering drawings (CAD PDFs), scanned documents, and images.

## Usage

```bash
# Inspect PDF page count and dimensions (mm / pt / orientation)
pdfvision info drawing.pdf

# Render page 1 at 150 DPI to PNG
pdfvision render drawing.pdf --page 1 --dpi 150 -o page1.png

# Render only the bottom-right title block at 350 DPI (normalized x,y,w,h from top-left)
pdfvision render drawing.pdf --page 1 --dpi 350 --crop 0.65,0.78,0.35,0.22 -o titleblock.png

# Native OS OCR on an image or PDF page (optional --crop and --json)
pdfvision ocr scan.pdf --page 1 --dpi 200 --lang zh-Hans,en-US
pdfvision ocr titleblock.png --json
```

## License

MIT
