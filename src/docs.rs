//! Cards for files that aren't photos or videos: text and code pages, PDF first pages, SVG
//! drawings, generated covers for music without art, and a fallback card for everything else.
//! Each renders to a plain image on a loader worker, so these cards animate, zoom and appear in
//! the review grid exactly like photos, and the UI thread never does any of this work.

use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use egui::{Color32, ColorImage};
use resvg::{tiny_skia, usvg};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Graphics::Imaging::BitmapEncoder;
use windows::Storage::Streams::{IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IStream, STGM_READ, STGM_SHARE_DENY_NONE, STREAM_SEEK_SET,
};
use windows::Win32::System::WinRT::{BSOS_DEFAULT, CreateRandomAccessStreamOverStream, CreateStreamOverRandomAccessStream};
use windows::Win32::UI::Shell::{SHCreateStreamOnFileEx, SHFILEINFOW, SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW};
use windows::core::{HSTRING, w};
use windows_numerics::Vector2;

use crate::decode::{self, Decoder, Meta};

/// Width / height of a text page and of the fallback card.
const PAGE_ASPECT: f32 = 0.8;
/// How much of a text file is read for its card.
const TEXT_BYTES: usize = 96 * 1024;
/// Documents re-render sharper for zooming, up to this long side.
pub const DOC_FULL_SIDE: u32 = 2800;

fn err(e: windows::core::Error) -> String {
    e.message().to_string()
}

/// A page-shaped size that fits in `max`.
fn page_size(max: (u32, u32), aspect: f32) -> (u32, u32) {
    let w = (max.0 as f32).min(max.1 as f32 * aspect).max(64.0);
    (w.round() as u32, (w / aspect).round() as u32)
}

// ---- Direct2D canvas ----------------------------------------------------------------

/// Software Direct2D drawing into a WIC bitmap, read back as an egui image.
struct Canvas {
    bitmap: IWICBitmap,
    rt: ID2D1RenderTarget,
    dw: IDWriteFactory,
    w: u32,
    h: u32,
}

fn rgb(c: Color32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.r() as f32 / 255.0, g: c.g() as f32 / 255.0, b: c.b() as f32 / 255.0, a: c.a() as f32 / 255.0 }
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

impl Canvas {
    fn new(dec: &Decoder, w: u32, h: u32, bg: Color32) -> Result<Canvas, String> {
        unsafe {
            let bitmap = dec.wic().CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnDemand).map_err(err)?;
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(err)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let rt = d2d.CreateWicBitmapRenderTarget(&bitmap, &props).map_err(err)?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(err)?;
            rt.BeginDraw();
            rt.Clear(Some(&rgb(bg)));
            Ok(Canvas { bitmap, rt, dw, w, h })
        }
    }

    fn brush(&self, c: Color32) -> Result<ID2D1SolidColorBrush, String> {
        unsafe { self.rt.CreateSolidColorBrush(&rgb(c), None).map_err(err) }
    }

    /// A text layout box. `bold`: semibold weight.
    fn layout(&self, text: &str, family: &str, size: f32, bold: bool, max_w: f32, max_h: f32) -> Result<IDWriteTextLayout, String> {
        unsafe {
            let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            let format = self
                .dw
                .CreateTextFormat(&HSTRING::from(family), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))
                .map_err(err)?;
            let wide: Vec<u16> = text.encode_utf16().collect();
            self.dw.CreateTextLayout(&wide, &format, max_w, max_h).map_err(err)
        }
    }

    fn draw(&self, layout: &IDWriteTextLayout, x: f32, y: f32, c: Color32) -> Result<(), String> {
        let b = self.brush(c)?;
        unsafe { self.rt.DrawTextLayout(Vector2 { x, y }, layout, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP) };
        Ok(())
    }

    /// Draw an egui image scaled into `r`.
    fn image(&self, img: &ColorImage, r: D2D_RECT_F) -> Result<(), String> {
        let [w, h] = img.resolution();
        let bgra: Vec<u8> = img.pixels().iter().flat_map(|c| [c.b(), c.g(), c.r(), c.a()]).collect();
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            let bmp = self
                .rt
                .CreateBitmap(D2D_SIZE_U { width: w as u32, height: h as u32 }, Some(bgra.as_ptr() as *const _), (w * 4) as u32, &props)
                .map_err(err)?;
            self.rt.DrawBitmap(&bmp, Some(&r), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
        Ok(())
    }

    fn finish(self) -> Result<ColorImage, String> {
        unsafe {
            self.rt.EndDraw(None, None).map_err(err)?;
            let (w, h) = (self.w as usize, self.h as usize);
            let mut buf = vec![0u8; w * h * 4];
            self.bitmap.CopyPixels(std::ptr::null(), (w * 4) as u32, &mut buf).map_err(err)?;
            let pixels = buf.chunks_exact(4).map(|p| Color32::from_rgba_premultiplied(p[2], p[1], p[0], p[3])).collect();
            Ok(ColorImage::new([w, h], pixels))
        }
    }
}

// ---- text and code ------------------------------------------------------------------

const PAGE_BG: Color32 = Color32::from_rgb(27, 29, 34);
const PAGE_TEXT: Color32 = Color32::from_rgb(214, 218, 224);
const PAGE_DIM: Color32 = Color32::from_rgb(96, 102, 114);

/// Text from bytes: UTF-8/UTF-16 by BOM, UTF-8, else the system code page. `None` for binary data.
fn decode_text(bytes: &[u8]) -> Option<String> {
    if let Some(b) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return Some(String::from_utf16_lossy(&units));
    }
    if let Some(b) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return Some(String::from_utf16_lossy(&units));
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s.to_string()),
        // Cut mid-character at the read limit: keep the valid part.
        Err(e) if e.valid_up_to() + 4 >= bytes.len() => Some(String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned()),
        Err(_) => Some(ansi_to_string(bytes)),
    }
}

fn ansi_to_string(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
    unsafe {
        let n = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        let mut wide = vec![0u16; n.max(0) as usize];
        MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide));
        String::from_utf16_lossy(&wide)
    }
}

/// Split one CSV line, honouring double quotes.
fn csv_fields(line: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == sep && !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Lay a CSV out as aligned columns. Returns the lines, the header line count and a summary.
fn csv_table(text: &str, tab: bool) -> (Vec<String>, usize, String) {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let first = lines.first().copied().unwrap_or("");
    let sep = if tab {
        '\t'
    } else if first.matches(';').count() > first.matches(',').count() {
        ';'
    } else {
        ','
    };
    let rows: Vec<Vec<String>> = lines.iter().take(120).map(|l| csv_fields(l, sep)).collect();
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in &rows {
        for (i, f) in row.iter().enumerate() {
            widths[i] = widths[i].max(f.chars().count().min(24));
        }
    }
    let cell = |f: &str, w: usize| {
        let n = f.chars().count();
        if n > w { format!("{}…", f.chars().take(w.saturating_sub(1)).collect::<String>()) } else { format!("{f:<w$}") }
    };
    let mut out = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        let line: Vec<String> = (0..cols).map(|i| cell(row.get(i).map_or("", String::as_str), widths[i])).collect();
        out.push(line.join(" │ "));
        if r == 0 {
            out.push(widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("─┼─"));
        }
    }
    let summary = format!("{} rows × {cols} columns", lines.len().saturating_sub(1));
    (out, 2.min(rows.len() + 1), summary)
}

pub fn render_text(dec: &Decoder, path: &Path, max: (u32, u32)) -> Result<(ColorImage, Meta), String> {
    let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    std::fs::File::open(path).and_then(|f| f.take(TEXT_BYTES as u64).read_to_end(&mut bytes)).map_err(|e| e.to_string())?;
    let complete = bytes.len() as u64 >= file_len;
    let mut text = decode_text(&bytes).ok_or("Binary file")?;
    let ext = crate::media::ext_of(path);

    // Minified JSON reads better pretty-printed.
    if ext == "json" && complete && text.lines().count() <= 3 {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            text = serde_json::to_string_pretty(&v).unwrap_or(text);
        }
    }

    let mut bold_lines = 0usize; // leading header lines (CSV)
    let detail;
    let lines: Vec<String> = if matches!(ext.as_str(), "csv" | "tsv") {
        let (l, head, summary) = csv_table(&text, ext == "tsv");
        bold_lines = head.min(1);
        detail = summary;
        l
    } else {
        let n = if complete { Some(text.lines().count()) } else { count_lines(path, file_len) };
        detail = match n {
            Some(1) => "1 line".into(),
            Some(n) => format!("{n} lines"),
            None => "large text file".into(),
        };
        text.lines().map(|l| l.replace('\t', "    ")).collect()
    };

    let (w, h) = page_size(max, PAGE_ASPECT);
    let (wf, hf) = (w as f32, h as f32);
    let font = wf / 48.0;
    let line_h = (font * 1.45).round().max(1.0);
    let margin = font * 1.8;
    let visible = (((hf - margin * 2.0) / line_h).floor() as usize).max(1);
    let shown: Vec<String> = lines.iter().take(visible).map(|l| l.chars().take(260).collect()).collect();
    let digits = (shown.len().max(1)).to_string().len().max(2);
    let gutter = font * 0.6 * digits as f32 + font * 1.2;

    let c = Canvas::new(dec, w, h, PAGE_BG)?;
    let numbers: String = (1..=shown.len()).map(|n| n.to_string()).collect::<Vec<_>>().join("\n");
    let body = shown.join("\n");
    let text_w = wf - margin * 2.0 - gutter;
    let text_h = hf - margin * 2.0;
    let gl = c.layout(&numbers, "Consolas", font, false, gutter - font * 0.9, text_h)?;
    let bl = c.layout(&body, "Consolas", font, false, 100_000.0, text_h)?;
    unsafe {
        for l in [&gl, &bl] {
            l.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).map_err(err)?;
            l.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line_h, line_h * 0.78).map_err(err)?;
        }
        gl.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING).map_err(err)?;
        // Bold: Markdown headings and the CSV header.
        let mut pos = 0u32;
        for (i, line) in shown.iter().enumerate() {
            let len = line.encode_utf16().count() as u32;
            let heading = (ext == "md" || ext == "markdown") && line.trim_start().starts_with('#');
            if heading || i < bold_lines {
                bl.SetFontWeight(DWRITE_FONT_WEIGHT_BOLD, DWRITE_TEXT_RANGE { startPosition: pos, length: len }).map_err(err)?;
            }
            pos += len + 1;
        }
    }
    c.draw(&gl, margin, margin, PAGE_DIM)?;
    unsafe { c.rt.PushAxisAlignedClip(&rect(margin + gutter, margin, margin + gutter + text_w, hf - margin), D2D1_ANTIALIAS_MODE_ALIASED) };
    c.draw(&bl, margin + gutter, margin, PAGE_TEXT)?;
    unsafe { c.rt.PopAxisAlignedClip() };
    let img = c.finish()?;
    Ok((img, Meta { detail: Some(detail), ..Default::default() }))
}

/// Count lines of a text file too big to read whole for the card (up to 16 MB).
fn count_lines(path: &Path, len: u64) -> Option<usize> {
    if len > 16 << 20 {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    Some(data.iter().filter(|&&b| b == b'\n').count() + usize::from(!data.ends_with(b"\n")))
}

// ---- PDF ----------------------------------------------------------------------------

/// The first page, rendered by Windows' own PDF engine (Windows.Data.Pdf).
pub fn render_pdf(dec: &Decoder, path: &Path, max: (u32, u32)) -> Result<(ColorImage, Meta), String> {
    let max = (max.0.min(DOC_FULL_SIDE), max.1.min(DOC_FULL_SIDE));
    // WinRT async calls are waited on here, which is only safe outside the loader's STA.
    let (bytes, pages) = std::thread::scope(|s| {
        s.spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let r = pdf_page_bmp(path, max);
            CoUninitialize();
            r
        })
        .join()
        .unwrap_or_else(|_| Err("PDF renderer crashed".into()))
    })?;
    let img = dec.decode_bytes(&bytes, max)?;
    let detail = if pages == 1 { "1 page".to_string() } else { format!("{pages} pages") };
    Ok((img, Meta { detail: Some(detail), ..Default::default() }))
}

fn pdf_page_bmp(path: &Path, max: (u32, u32)) -> Result<(Vec<u8>, u32), String> {
    unsafe {
        let file: IStream =
            SHCreateStreamOnFileEx(&HSTRING::from(path.as_os_str()), STGM_READ.0 | STGM_SHARE_DENY_NONE.0, 0, false, None).map_err(err)?;
        let input: IRandomAccessStream = CreateRandomAccessStreamOverStream(&file, BSOS_DEFAULT).map_err(err)?;
        let doc = PdfDocument::LoadFromStreamAsync(&input).map_err(err)?.join().map_err(err)?;
        let pages = doc.PageCount().map_err(err)?;
        let page = doc.GetPage(0).map_err(err)?;
        let size = page.Size().map_err(err)?;
        let scale = (max.0 as f32 / size.Width.max(1.0)).min(max.1 as f32 / size.Height.max(1.0));
        let opts = PdfPageRenderOptions::new().map_err(err)?;
        opts.SetDestinationWidth((size.Width * scale).round().max(1.0) as u32).map_err(err)?;
        opts.SetDestinationHeight((size.Height * scale).round().max(1.0) as u32).map_err(err)?;
        // BMP: no compression to pay for on either side.
        opts.SetBitmapEncoderId(BitmapEncoder::BmpEncoderId().map_err(err)?).map_err(err)?;
        let out = InMemoryRandomAccessStream::new().map_err(err)?;
        page.RenderWithOptionsToStreamAsync(&out, &opts).map_err(err)?.join().map_err(err)?;
        let n = out.Size().map_err(err)? as usize;
        let stream: IStream = CreateStreamOverRandomAccessStream(&out).map_err(err)?;
        stream.Seek(0, STREAM_SEEK_SET, None).map_err(err)?;
        let mut buf = vec![0u8; n];
        let mut read = 0u32;
        stream.Read(buf.as_mut_ptr() as *mut _, n as u32, Some(&mut read)).ok().map_err(err)?;
        buf.truncate(read as usize);
        Ok((buf, pages))
    }
}

// ---- SVG ----------------------------------------------------------------------------

/// System fonts for text inside SVGs, loaded the first time one needs them.
static SVG_FONTS: LazyLock<usvg::FontdbResolver> = LazyLock::new(usvg::FontdbResolver::system);

pub fn render_svg(path: &Path, max: (u32, u32)) -> Result<(ColorImage, Meta), String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let opt = usvg::Options { resources_dir: path.parent().map(Path::to_path_buf), ..Default::default() };
    let resolvers = usvg::Resolvers { font: &*SVG_FONTS, ..Default::default() };
    let tree = usvg::Tree::from_data(&data, &opt, &resolvers).map_err(|e| e.to_string())?;
    let (sw, sh) = (tree.size().width(), tree.size().height());
    let max = (max.0.min(DOC_FULL_SIDE), max.1.min(DOC_FULL_SIDE));
    // Vector art scales up to fill the card.
    let s = (max.0 as f32 / sw).min(max.1 as f32 / sh);
    let (tw, th) = ((sw * s).round().max(1.0) as u32, (sh * s).round().max(1.0) as u32);
    let mut pix = tiny_skia::Pixmap::new(tw, th).ok_or("SVG too large")?;
    // Light checkerboard behind transparent parts, as image editors do.
    let cell = (tw.max(th) / 48).max(8);
    for (i, px) in pix.data_mut().chunks_exact_mut(4).enumerate() {
        let (x, y) = (i as u32 % tw, i as u32 / tw);
        let v = if (x / cell + y / cell) % 2 == 0 { 255 } else { 232 };
        px.copy_from_slice(&[v, v, v, 255]);
    }
    resvg::render(&tree, tiny_skia::Transform::from_scale(tw as f32 / sw, th as f32 / sh), &mut pix.as_mut());
    let pixels = pix.data().chunks_exact(4).map(|p| Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3])).collect();
    let detail = format!("{}×{} vector", sw.round(), sh.round());
    Ok((ColorImage::new([tw as usize, th as usize], pixels), Meta { detail: Some(detail), ..Default::default() }))
}

// ---- generated music cover ----------------------------------------------------------

/// A cover for music without embedded art: a gradient from the name, a note, title and artist.
pub fn generated_cover(dec: &Decoder, seed: &str, title: &str, artist: Option<&str>, max: (u32, u32)) -> Result<ColorImage, String> {
    let side = max.0.min(max.1).min(1400).max(64);
    let s = side as f32;
    let hash = seed.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    let hue = (hash % 360) as f32;
    let a = hsv(hue, 0.55, 0.42);
    let b = hsv((hue + 48.0) % 360.0, 0.65, 0.18);
    let c = Canvas::new(dec, side, side, b)?;
    unsafe {
        let stops = [D2D1_GRADIENT_STOP { position: 0.0, color: rgb(a) }, D2D1_GRADIENT_STOP { position: 1.0, color: rgb(b) }];
        let coll = c.rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).map_err(err)?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2 { x: 0.0, y: 0.0 }, endPoint: Vector2 { x: s, y: s } };
        let brush = c.rt.CreateLinearGradientBrush(&props, None, &coll).map_err(err)?;
        c.rt.FillRectangle(&rect(0.0, 0.0, s, s), &brush);
    }
    // Title and artist at the top: the bottom of a music card belongs to the visualizer.
    let pad = s * 0.08;
    let tl = c.layout(title, "Segoe UI", s * 0.07, true, s - pad * 2.0, s * 0.2)?;
    unsafe { tl.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP).map_err(err)? };
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { tl.GetMetrics(&mut metrics).map_err(err)? };
    c.draw(&tl, pad, pad, Color32::WHITE)?;
    if let Some(ar) = artist {
        let al = c.layout(ar, "Segoe UI", s * 0.045, false, s - pad * 2.0, s * 0.07)?;
        c.draw(&al, pad, pad + metrics.height.min(s * 0.2) + s * 0.01, Color32::from_white_alpha(190))?;
    }
    let note = c.layout("♫", "Segoe UI Symbol", s * 0.3, false, s, s * 0.45)?;
    unsafe { note.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).map_err(err)? };
    c.draw(&note, 0.0, s * 0.3, Color32::from_white_alpha(60))?;
    c.finish()
}

fn hsv(h: f32, s: f32, v: f32) -> Color32 {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let f = |v: f32| ((v + m) * 255.0).round() as u8;
    Color32::from_rgb(f(r), f(g), f(b))
}

// ---- fallback -----------------------------------------------------------------------

/// Explorer's description of a file type, e.g. "Microsoft Word Document".
pub fn shell_type_name(path: &Path) -> Option<String> {
    unsafe {
        let mut info = SHFILEINFOW::default();
        let ok = SHGetFileInfoW(
            &HSTRING::from(path.as_os_str()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        );
        if ok == 0 {
            return None;
        }
        let n = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(info.szTypeName.len());
        let s = String::from_utf16_lossy(&info.szTypeName[..n]);
        (!s.is_empty()).then_some(s)
    }
}

/// Any other file: Explorer's own preview if it has one (Office documents show their first
/// page), otherwise the file's icon on a card with its name. Never opens the file in its app.
pub fn render_fallback(dec: &Decoder, path: &Path, max: (u32, u32)) -> Result<(ColorImage, Meta), String> {
    let meta = Meta { detail: shell_type_name(path), ..Default::default() };
    if let Ok(img) = decode::shell_thumbnail(path, max.0.max(max.1).min(1024), true) {
        return Ok((img, meta));
    }
    let icon = decode::shell_thumbnail(path, 256, false).ok();
    let (w, h) = page_size((max.0.min(1400), max.1.min(1750)), PAGE_ASPECT);
    let (wf, hf) = (w as f32, h as f32);
    let c = Canvas::new(dec, w, h, Color32::from_rgb(32, 34, 40))?;
    let icon_side = wf * 0.34;
    let icon_top = hf * 0.2;
    if let Some(icon) = &icon {
        c.image(icon, rect((wf - icon_side) / 2.0, icon_top, (wf + icon_side) / 2.0, icon_top + icon_side))?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name_top = icon_top + icon_side + hf * 0.07;
    let nl = c.layout(&name, "Segoe UI", wf * 0.05, true, wf * 0.84, hf * 0.2)?;
    unsafe {
        nl.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).map_err(err)?;
        nl.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK).map_err(err)?;
    }
    c.draw(&nl, wf * 0.08, name_top, Color32::from_rgb(232, 234, 238))?;
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe { nl.GetMetrics(&mut m).map_err(err)? };
    if let Some(t) = &meta.detail {
        let tl = c.layout(t, "Segoe UI", wf * 0.034, false, wf * 0.84, hf * 0.1)?;
        unsafe { tl.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).map_err(err)? };
        c.draw(&tl, wf * 0.08, name_top + m.height.min(hf * 0.2) + hf * 0.02, Color32::from_rgb(132, 138, 150))?;
    }
    Ok((c.finish()?, meta))
}
