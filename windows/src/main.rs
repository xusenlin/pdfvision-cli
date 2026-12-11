use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::json;
use windows::core::{HSTRING, Result as WinResult};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Foundation::Rect;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapBounds, BitmapDecoder, BitmapEncoder, BitmapPixelFormat, BitmapTransform, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::{CreationCollisionOption, FileAccessMode, StorageFile, StorageFolder};
use windows::Storage::Streams::InMemoryRandomAccessStream;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "\
pdfvision - Native PDF rendering & OCR CLI (Windows WinRT)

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
";

#[derive(Clone, Copy)]
struct CropRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn main() -> ExitCode {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let res = match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print!("{HELP}");
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("pdfvision {VERSION}");
            Ok(())
        }
        "info" => cmd_info(&args[1..]),
        "render" => cmd_render(&args[1..]),
        "ocr" => cmd_ocr(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'. Run `pdfvision --help` for usage.")),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn parse_crop(raw: &str) -> Result<CropRect, String> {
    let parts: Vec<&str> = raw.split(',').map(|s| s.trim()).collect();
    if parts.len() != 4 {
        return Err(format!("invalid --crop value '{raw}', expected x,y,w,h in [0,1]"));
    }
    let x: f64 = parts[0].parse().map_err(|_| format!("invalid crop x: {}", parts[0]))?;
    let y: f64 = parts[1].parse().map_err(|_| format!("invalid crop y: {}", parts[1]))?;
    let w: f64 = parts[2].parse().map_err(|_| format!("invalid crop w: {}", parts[2]))?;
    let h: f64 = parts[3].parse().map_err(|_| format!("invalid crop h: {}", parts[3]))?;
    if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) || w <= 0.0 || h <= 0.0 {
        return Err(format!("invalid --crop bounds '{raw}'"));
    }
    Ok(CropRect {
        x,
        y,
        w: w.min(1.0 - x),
        h: h.min(1.0 - y),
    })
}

fn abs_path_string(p: &str) -> Result<String, String> {
    let pb = PathBuf::from(p);
    let abs = if pb.is_absolute() {
        pb
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(pb)
    };
    Ok(abs.to_string_lossy().to_string())
}

fn open_pdf(path: &str) -> Result<PdfDocument, String> {
    let abs = abs_path_string(path)?;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(&abs))
        .map_err(|e| format!("open file failed: {e}"))?
        .get()
        .map_err(|e| format!("open file failed: {e}"))?;
    PdfDocument::LoadFromFileAsync(&file)
        .map_err(|e| format!("load PDF failed: {e}"))?
        .get()
        .map_err(|e| format!("load PDF failed: {e}"))
}

fn render_pdf_page_to_stream(
    doc: &PdfDocument,
    page_num: u32,
    dpi: f64,
    crop: Option<CropRect>,
) -> Result<(InMemoryRandomAccessStream, u32, u32), String> {
    let count = doc.PageCount().map_err(|e| e.to_string())?;
    if page_num == 0 || page_num > count {
        return Err(format!("page {page_num} out of range (1..{count})"));
    }
    let page = doc.GetPage(page_num - 1).map_err(|e| e.to_string())?;
    let size = page.Size().map_err(|e| e.to_string())?;
    // WinRT PdfPage.Size is in DIPs (96 DPI).
    let dip_w = size.Width as f64;
    let dip_h = size.Height as f64;
    let region = crop.unwrap_or(CropRect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 });

    let scale = dpi.clamp(36.0, 600.0) / 96.0;
    let mut dst_w = dip_w * region.w * scale;
    let mut dst_h = dip_h * region.h * scale;
    let max_side = 8192.0;
    let longest = dst_w.max(dst_h);
    if longest > max_side {
        let r = max_side / longest;
        dst_w *= r;
        dst_h *= r;
    }
    let out_w = dst_w.round().max(1.0) as u32;
    let out_h = dst_h.round().max(1.0) as u32;

    let opts = PdfPageRenderOptions::new().map_err(|e| e.to_string())?;
    opts.SetSourceRect(Rect {
        X: (region.x * dip_w) as f32,
        Y: (region.y * dip_h) as f32,
        Width: (region.w * dip_w) as f32,
        Height: (region.h * dip_h) as f32,
    })
    .map_err(|e| e.to_string())?;
    opts.SetDestinationWidth(out_w).map_err(|e| e.to_string())?;
    opts.SetDestinationHeight(out_h).map_err(|e| e.to_string())?;

    let stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    page.RenderWithOptionsToStreamAsync(&stream, &opts)
        .map_err(|e| format!("render PDF page failed: {e}"))?
        .get()
        .map_err(|e| format!("render PDF page failed: {e}"))?;
    stream.Seek(0).map_err(|e| e.to_string())?;
    Ok((stream, out_w, out_h))
}

fn save_stream_as_png(stream: &InMemoryRandomAccessStream, out_path: &str) -> Result<(), String> {
    let abs = abs_path_string(out_path)?;
    let p = Path::new(&abs);
    let parent = p.parent().ok_or_else(|| "invalid output path".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let file_name = p
        .file_name()
        .ok_or_else(|| "invalid output filename".to_string())?
        .to_string_lossy()
        .to_string();

    let decoder = BitmapDecoder::CreateAsync(stream)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    let bitmap = decoder
        .GetSoftwareBitmapAsync()
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;

    let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(parent.to_string_lossy().as_ref()))
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    let out_file = folder
        .CreateFileAsync(&HSTRING::from(&file_name), CreationCollisionOption::ReplaceExisting)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    let out_stream = out_file
        .OpenAsync(FileAccessMode::ReadWrite)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;

    let encoder = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId().map_err(|e| e.to_string())?, &out_stream)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    encoder.SetSoftwareBitmap(&bitmap).map_err(|e| e.to_string())?;
    encoder.FlushAsync().map_err(|e| e.to_string())?.get().map_err(|e| e.to_string())?;
    Ok(())
}

fn load_image_bitmap(path: &str, crop: Option<CropRect>) -> Result<SoftwareBitmap, String> {
    let abs = abs_path_string(path)?;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(&abs))
        .map_err(|e| format!("open image failed: {e}"))?
        .get()
        .map_err(|e| format!("open image failed: {e}"))?;
    let stream = file
        .OpenAsync(FileAccessMode::Read)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    let decoder = BitmapDecoder::CreateAsync(&stream)
        .map_err(|e| format!("decode image failed: {e}"))?
        .get()
        .map_err(|e| format!("decode image failed: {e}"))?;

    if let Some(c) = crop {
        let w = decoder.PixelWidth().map_err(|e| e.to_string())? as f64;
        let h = decoder.PixelHeight().map_err(|e| e.to_string())? as f64;
        let transform = BitmapTransform::new().map_err(|e| e.to_string())?;
        transform
            .SetBounds(BitmapBounds {
                X: (c.x * w).floor() as u32,
                Y: (c.y * h).floor() as u32,
                Width: (c.w * w).round().max(1.0) as u32,
                Height: (c.h * h).round().max(1.0) as u32,
            })
            .map_err(|e| e.to_string())?;
        decoder
            .GetSoftwareBitmapTransformedAsync(
                BitmapPixelFormat::Bgra8,
                windows::Graphics::Imaging::BitmapAlphaMode::Premultiplied,
                &transform,
                windows::Graphics::Imaging::ExifOrientationMode::RespectExifOrientation,
                windows::Graphics::Imaging::ColorManagementMode::ColorManageToSRgb,
            )
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())
    } else {
        decoder
            .GetSoftwareBitmapAsync()
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())
    }
}

fn create_ocr_engine(langs: &[String]) -> WinResult<OcrEngine> {
    for lang_tag in langs {
        if let Ok(lang) = Language::CreateLanguage(&HSTRING::from(lang_tag)) {
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                return Ok(engine);
            }
        }
    }
    OcrEngine::TryCreateFromUserProfileLanguages()
}

fn cmd_info(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or_else(|| "usage: pdfvision info <file.pdf>".to_string())?;
    let doc = open_pdf(path)?;
    let count = doc.PageCount().map_err(|e| e.to_string())?;
    let mut pages = Vec::with_capacity(count as usize);
    for i in 0..count {
        let page = doc.GetPage(i).map_err(|e| e.to_string())?;
        let size = page.Size().map_err(|e| e.to_string())?;
        let w_pt = (size.Width as f64) * 72.0 / 96.0;
        let h_pt = (size.Height as f64) * 72.0 / 96.0;
        let w_mm = (w_pt * 25.4 / 72.0 * 10.0).round() / 10.0;
        let h_mm = (h_pt * 25.4 / 72.0 * 10.0).round() / 10.0;
        pages.push(json!({
            "page": i + 1,
            "widthPt": (w_pt * 10.0).round() / 10.0,
            "heightPt": (h_pt * 10.0).round() / 10.0,
            "widthMm": w_mm,
            "heightMm": h_mm,
            "orientation": if w_pt >= h_pt { "landscape" } else { "portrait" },
        }));
    }
    println!("{}", json!({
        "ok": true,
        "path": path,
        "pageCount": count,
        "pages": pages,
    }));
    Ok(())
}

fn cmd_render(args: &[String]) -> Result<(), String> {
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut page: u32 = 1;
    let mut dpi: f64 = 150.0;
    let mut crop: Option<CropRect> = None;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--page" => {
                i += 1;
                page = args.get(i).ok_or("missing --page")?.parse().map_err(|_| "invalid --page")?;
            }
            "--dpi" => {
                i += 1;
                dpi = args.get(i).ok_or("missing --dpi")?.parse().map_err(|_| "invalid --dpi")?;
            }
            "--crop" => {
                i += 1;
                crop = Some(parse_crop(args.get(i).ok_or("missing --crop")?)?);
            }
            "-o" | "--output" => {
                i += 1;
                output = Some(args.get(i).ok_or("missing --output")?.clone());
            }
            _ if a.starts_with("--page=") => {
                page = a["--page=".len()..].parse().map_err(|_| "invalid --page")?;
            }
            _ if a.starts_with("--dpi=") => {
                dpi = a["--dpi=".len()..].parse().map_err(|_| "invalid --dpi")?;
            }
            _ if a.starts_with("--crop=") => {
                crop = Some(parse_crop(&a["--crop=".len()..])?);
            }
            _ if a.starts_with("--output=") => {
                output = Some(a["--output=".len()..].to_string());
            }
            _ if a.starts_with('-') => return Err(format!("unknown flag: {a}")),
            _ => input = Some(a.to_string()),
        }
        i += 1;
    }

    let input_path = input.ok_or("missing input PDF path")?;
    let out_path = output.ok_or("missing --output <out.png>")?;
    let doc = open_pdf(&input_path)?;
    let count = doc.PageCount().map_err(|e| e.to_string())?;
    let (stream, w, h) = render_pdf_page_to_stream(&doc, page, dpi, crop)?;
    save_stream_as_png(&stream, &out_path)?;

    println!("{}", json!({
        "ok": true,
        "page": page,
        "pageCount": count,
        "dpi": dpi,
        "width": w,
        "height": h,
        "output": out_path,
    }));
    Ok(())
}

fn cmd_ocr(args: &[String]) -> Result<(), String> {
    let mut input: Option<String> = None;
    let mut page: u32 = 1;
    let mut dpi: f64 = 200.0;
    let mut crop: Option<CropRect> = None;
    let mut langs: Vec<String> = vec!["zh-Hans".into(), "en-US".into()];
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--page" => {
                i += 1;
                page = args.get(i).ok_or("missing --page")?.parse().map_err(|_| "invalid --page")?;
            }
            "--dpi" => {
                i += 1;
                dpi = args.get(i).ok_or("missing --dpi")?.parse().map_err(|_| "invalid --dpi")?;
            }
            "--crop" => {
                i += 1;
                crop = Some(parse_crop(args.get(i).ok_or("missing --crop")?)?);
            }
            "--lang" => {
                i += 1;
                langs = args.get(i).ok_or("missing --lang")?.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            }
            "--json" => as_json = true,
            _ if a.starts_with("--page=") => {
                page = a["--page=".len()..].parse().map_err(|_| "invalid --page")?;
            }
            _ if a.starts_with("--dpi=") => {
                dpi = a["--dpi=".len()..].parse().map_err(|_| "invalid --dpi")?;
            }
            _ if a.starts_with("--crop=") => {
                crop = Some(parse_crop(&a["--crop=".len()..])?);
            }
            _ if a.starts_with("--lang=") => {
                langs = a["--lang=".len()..].split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            }
            _ if a.starts_with('-') => return Err(format!("unknown flag: {a}")),
            _ => input = Some(a.to_string()),
        }
        i += 1;
    }

    let input_path = input.ok_or("missing input file path")?;
    let bitmap = if input_path.to_lowercase().ends_with(".pdf") {
        let doc = open_pdf(&input_path)?;
        let (stream, _, _) = render_pdf_page_to_stream(&doc, page, dpi, crop)?;
        let decoder = BitmapDecoder::CreateAsync(&stream)
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())?;
        decoder
            .GetSoftwareBitmapAsync()
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())?
    } else {
        load_image_bitmap(&input_path, crop)?
    };

    let engine = create_ocr_engine(&langs).map_err(|e| format!("failed to initialize Windows OCR engine: {e}"))?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("Windows OCR failed: {e}"))?
        .get()
        .map_err(|e| format!("Windows OCR failed: {e}"))?;

    let ocr_lines = result.Lines().map_err(|e| e.to_string())?;
    let count = ocr_lines.Size().map_err(|e| e.to_string())?;
    let mut lines = Vec::with_capacity(count as usize);
    for idx in 0..count {
        if let Ok(line) = ocr_lines.GetAt(idx) {
            if let Ok(text) = line.Text() {
                lines.push(text.to_string());
            }
        }
    }

    if as_json {
        let line_objs: Vec<_> = lines.iter().map(|t| json!({ "text": t })).collect();
        println!("{}", json!({
            "ok": true,
            "path": input_path,
            "lineCount": lines.len(),
            "text": lines.join("\n"),
            "lines": line_objs,
        }));
    } else {
        println!("{}", lines.join("\n"));
    }
    Ok(())
}
