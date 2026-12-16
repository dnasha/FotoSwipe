//! Image decoding through Windows Imaging Component (WIC), Explorer's thumbnail cache,
//! and embedded RAW previews. Every function here runs on a worker thread that has
//! called [`com_init`].

use std::path::Path;

use egui::{Color32, ColorImage};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, SIZE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HGDIOBJ,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_BIGGERSIZEOK,
    SIIGBF_THUMBNAILONLY,
};
use windows::core::HSTRING;

use crate::media::Kind;

pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

/// Facts about a photo for the info overlay.
#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub width: u32,
    pub height: u32,
    pub taken: Option<String>,
    pub camera: Option<String>,
    pub exposure: Option<String>,
    pub orientation: u32,
    /// Date taken as local seconds since 1970 (EXIF has no time zone).
    pub taken_secs: Option<i64>,
    /// What the info line shows for non-photos instead of pixel size: "12 pages",
    /// "Artist — Title", "ZIP archive".
    pub detail: Option<String>,
}

pub struct Decoder {
    factory: IWICImagingFactory,
}

pub struct Decoded {
    pub image: ColorImage,
    pub meta: Meta,
}

impl Decoder {
    pub fn new() -> windows::core::Result<Self> {
        let factory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        Ok(Decoder { factory })
    }

    /// Decode a still to fit within `max` (w, h), applying EXIF orientation.
    pub fn decode_still(&self, path: &Path, kind: Kind, max: (u32, u32)) -> Result<Decoded, String> {
        let mut meta = read_exif(path);
        // HEIF decoders apply the container's rotation themselves; EXIF orientation there is informational.
        let orient = if kind == Kind::Heif { 1 } else { meta.orientation.max(1) };

        let result = if kind == Kind::Raw {
            // The embedded JPEG is near-instant; full RAW demosaicing is the slow fallback.
            self.decode_raw_preview(path, orient, max)
                .or_else(|_| self.decode_file(path, orient, max))
        } else if kind == Kind::Heif && force_heif_fallback() {
            crate::mpv::decode_still(path, max)
        } else {
            self.decode_file(path, orient, max)
        };
        // HEIC/AVIF without the Windows codec (the HEVC one is a paid Store extension): FFmpeg via libmpv.
        let result = match result {
            Err(e) if kind == Kind::Heif => crate::mpv::decode_still(path, max).map_err(|e2| format!("{e} / {e2}")),
            r => r,
        };

        match result {
            Ok((image, w, h)) => {
                meta.width = w;
                meta.height = h;
                Ok(Decoded { image, meta })
            }
            Err(e) => {
                // Last resort: whatever Explorer can show (e.g. a codec pack we can't drive directly).
                let image = shell_thumbnail(path, max.0.max(max.1), true).map_err(|_| e)?;
                Ok(Decoded { image, meta })
            }
        }
    }

    fn decode_file(&self, path: &Path, orient: u32, max: (u32, u32)) -> Result<(ColorImage, u32, u32), String> {
        unsafe {
            let decoder = self
                .factory
                .CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .map_err(|e| format!("No decoder: {}", e.message()))?;
            self.decode_frame(&decoder, orient, max)
        }
    }

    unsafe fn decode_frame(&self, decoder: &IWICBitmapDecoder, orient: u32, max: (u32, u32)) -> Result<(ColorImage, u32, u32), String> {
        let err = |e: windows::core::Error| e.message().to_string();
        unsafe {
            let frame = decoder.GetFrame(0).map_err(err)?;
            let (mut w, mut h) = (0u32, 0u32);
            frame.GetSize(&mut w, &mut h).map_err(err)?;
            if w == 0 || h == 0 {
                return Err("Empty image".into());
            }
            let swaps = matches!(orient, 5..=8);
            let (ow, oh) = if swaps { (h, w) } else { (w, h) };
            let (tw, th) = fit(ow, oh, max.0, max.1);
            let (sw, sh) = if swaps { (th, tw) } else { (tw, th) };

            let mut source: IWICBitmapSource = frame.into();
            if (sw, sh) != (w, h) {
                let scaler = self.factory.CreateBitmapScaler().map_err(err)?;
                scaler.Initialize(&source, sw, sh, WICBitmapInterpolationModeFant).map_err(err)?;
                source = scaler.into();
            }
            if orient > 1 {
                let rot = self.factory.CreateBitmapFlipRotator().map_err(err)?;
                rot.Initialize(&source, orientation_transform(orient)).map_err(err)?;
                source = rot.into();
            }
            let conv = self.factory.CreateFormatConverter().map_err(err)?;
            conv.Initialize(&source, &GUID_WICPixelFormat32bppPRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                .map_err(err)?;

            let (fw, fh) = (tw as usize, th as usize);
            let mut pixels = vec![Color32::TRANSPARENT; fw * fh];
            // Premultiplied RGBA is exactly egui's Color32 layout: decode straight into it.
            let bytes = std::slice::from_raw_parts_mut(pixels.as_mut_ptr() as *mut u8, fw * fh * 4);
            conv.CopyPixels(std::ptr::null(), (fw * 4) as u32, bytes).map_err(err)?;
            Ok((ColorImage::new([fw, fh], pixels), ow, oh))
        }
    }

    /// Find the largest JPEG embedded in a RAW file and decode that.
    fn decode_raw_preview(&self, path: &Path, orient: u32, max: (u32, u32)) -> Result<(ColorImage, u32, u32), String> {
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        let mut best: Option<(u64, usize)> = None;
        let mut tried = 0;
        let mut i = 0;
        while i + 4 < data.len() && tried < 24 {
            if data[i] == 0xFF && data[i + 1] == 0xD8 && data[i + 2] == 0xFF && matches!(data[i + 3], 0xC0..=0xFE) {
                tried += 1;
                if let Ok(d) = self.decoder_from_memory(&data[i..]) {
                    let (mut w, mut h) = (0, 0);
                    let ok = unsafe { d.GetFrame(0).and_then(|f| f.GetSize(&mut w, &mut h)) }.is_ok();
                    let area = w as u64 * h as u64;
                    if ok && area > best.map_or(0, |b| b.0) {
                        best = Some((area, i));
                    }
                }
            }
            i += 1;
        }
        let (area, off) = best.ok_or("No embedded preview")?;
        if area < 640 * 480 {
            return Err("Embedded preview too small".into());
        }
        let d = self.decoder_from_memory(&data[off..]).map_err(|e| e.message().to_string())?;
        unsafe { self.decode_frame(&d, orient, max) }
    }

    /// Decode an encoded image held in memory (cover art, rendered PDF pages), fitted to `max`.
    pub fn decode_bytes(&self, bytes: &[u8], max: (u32, u32)) -> Result<ColorImage, String> {
        let d = self.decoder_from_memory(bytes).map_err(|e| e.message().to_string())?;
        unsafe { self.decode_frame(&d, 1, max) }.map(|(img, _, _)| img)
    }

    pub fn wic(&self) -> &IWICImagingFactory {
        &self.factory
    }

    fn decoder_from_memory(&self, bytes: &[u8]) -> windows::core::Result<IWICBitmapDecoder> {
        unsafe {
            let stream = self.factory.CreateStream()?;
            stream.InitializeFromMemory(bytes)?;
            self.factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
        }
    }
}

/// For testing the libmpv HEIC path on machines that have the Windows codec.
fn force_heif_fallback() -> bool {
    static F: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var_os("FOTOSWIPE_HEIC_FALLBACK").is_some())
}

impl Decoder {
    /// Write a small JPEG (thumbnail cache). Written to a temp file, then renamed into place.
    pub fn encode_jpeg(&self, img: &ColorImage, path: &Path) -> Result<(), String> {
        let err = |e: windows::core::Error| e.message().to_string();
        let [w, h] = img.resolution();
        if w == 0 || h == 0 {
            return Err("empty".into());
        }
        let tmp = path.with_extension("tmp");
        unsafe {
            let bytes = std::slice::from_raw_parts(img.pixels().as_ptr() as *const u8, w * h * 4);
            let bitmap = self
                .factory
                .CreateBitmapFromMemory(w as u32, h as u32, &GUID_WICPixelFormat32bppPRGBA, (w * 4) as u32, bytes)
                .map_err(err)?;
            let conv = self.factory.CreateFormatConverter().map_err(err)?;
            conv.Initialize(&bitmap, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                .map_err(err)?;
            let stream = self.factory.CreateStream().map_err(err)?;
            stream.InitializeFromFilename(&HSTRING::from(tmp.as_os_str()), GENERIC_WRITE.0).map_err(err)?;
            let encoder = self.factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).map_err(err)?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache).map_err(err)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut()).map_err(err)?;
            let frame = frame.ok_or("no frame")?;
            frame.Initialize(None).map_err(err)?;
            frame.SetSize(w as u32, h as u32).map_err(err)?;
            let mut fmt = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut fmt).map_err(err)?;
            frame.WriteSource(&conv, std::ptr::null()).map_err(err)?;
            frame.Commit().map_err(err)?;
            encoder.Commit().map_err(err)?;
            stream.Commit(windows::Win32::System::Com::STGC_DEFAULT).map_err(err)?;
        }
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    /// Decode any small file (e.g. a cached thumbnail) without orientation handling.
    pub fn decode_plain(&self, path: &Path, max: (u32, u32)) -> Result<ColorImage, String> {
        self.decode_file(path, 1, max).map(|(img, _, _)| img)
    }
}

/// Box-filter downscale (thumbnails and analysis); never upscales.
pub fn downscale(img: &ColorImage, max_side: usize) -> ColorImage {
    let [w, h] = img.resolution();
    let s = (max_side as f64 / w.max(h) as f64).min(1.0);
    if s >= 1.0 {
        return img.clone();
    }
    let (tw, th) = (((w as f64 * s).round() as usize).max(1), ((h as f64 * s).round() as usize).max(1));
    let mut out = Vec::with_capacity(tw * th);
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            let mut acc = [0u32; 4];
            for y in y0..y1 {
                for p in &img.pixels()[y * w + x0..y * w + x1] {
                    acc[0] += p.r() as u32;
                    acc[1] += p.g() as u32;
                    acc[2] += p.b() as u32;
                    acc[3] += p.a() as u32;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.push(Color32::from_rgba_premultiplied((acc[0] / n) as u8, (acc[1] / n) as u8, (acc[2] / n) as u8, (acc[3] / n) as u8));
        }
    }
    ColorImage::new([tw, th], out)
}

fn orientation_transform(o: u32) -> WICBitmapTransformOptions {
    match o {
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        5 => WICBitmapTransformOptions(WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0),
        6 => WICBitmapTransformRotate90,
        7 => WICBitmapTransformOptions(WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0),
        8 => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

/// Largest size with the same aspect ratio that fits in (mw, mh); never upscales.
#[cfg(test)]
#[test]
fn exif_date_secs() {
    assert_eq!(exif_secs("1970:01:02 00:00:01"), Some(86401));
    assert_eq!(exif_secs("2024:03:12 14:02:11"), Some(1710252131));
    assert_eq!(exif_secs("0000:00:00 00:00:00"), None);
}

pub fn fit(w: u32, h: u32, mw: u32, mh: u32) -> (u32, u32) {
    let s = (mw as f64 / w as f64).min(mh as f64 / h as f64).min(1.0);
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

/// Explorer's thumbnail (uses its cache; works for videos and anything with a shell codec).
pub fn shell_thumbnail(path: &Path, size: u32, thumbnail_only: bool) -> Result<ColorImage, String> {
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).map_err(|e| e.message().to_string())?;
        let mut flags = SIIGBF_BIGGERSIZEOK.0;
        if thumbnail_only {
            flags |= SIIGBF_THUMBNAILONLY.0;
        }
        let side = size as i32;
        let hbm = factory
            .GetImage(SIZE { cx: side, cy: side }, SIIGBF(flags))
            .map_err(|e| e.message().to_string())?;

        let mut bm = BITMAP::default();
        GetObjectW(HGDIOBJ(hbm.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        let (w, h) = (bm.bmWidth.max(0) as usize, bm.bmHeight.unsigned_abs() as usize);
        let mut bgra = vec![0u8; w * h * 4];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(None);
        let lines = GetDIBits(dc, hbm, 0, h as u32, Some(bgra.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        if lines == 0 || w == 0 || h == 0 {
            return Err("Thumbnail unavailable".into());
        }
        let opaque = bgra.chunks_exact(4).all(|p| p[3] == 0);
        let pixels = bgra
            .chunks_exact(4)
            .map(|p| {
                if opaque {
                    Color32::from_rgb(p[2], p[1], p[0])
                } else {
                    Color32::from_rgba_premultiplied(p[2], p[1], p[0], p[3])
                }
            })
            .collect();
        Ok(ColorImage::new([w, h], pixels))
    }
}

pub fn read_exif(path: &Path) -> Meta {
    let mut meta = Meta { orientation: 1, ..Default::default() };
    let Ok(file) = std::fs::File::open(path) else { return meta };
    let mut reader = std::io::BufReader::new(file);
    let Ok(exif) = exif::Reader::new().read_from_container(&mut reader) else { return meta };
    use exif::{In, Tag, Value};

    let text = |tag: Tag| -> Option<String> {
        let f = exif.get_field(tag, In::PRIMARY)?;
        let s = f.display_value().to_string();
        let s = s.trim_matches('"').trim().to_string();
        (!s.is_empty()).then_some(s)
    };

    if let Some(f) = exif.get_field(Tag::Orientation, In::PRIMARY) {
        meta.orientation = f.value.get_uint(0).unwrap_or(1);
    }
    let raw_date = text(Tag::DateTimeOriginal).or_else(|| text(Tag::DateTime));
    meta.taken_secs = raw_date.as_deref().and_then(exif_secs);
    meta.taken = raw_date.map(|s| pretty_exif_date(&s));

    let make = text(Tag::Make).unwrap_or_default();
    let model = text(Tag::Model).unwrap_or_default();
    // "Canon Canon EOS R5" -> "Canon EOS R5"
    let first = make.split_whitespace().next().unwrap_or("");
    meta.camera = if model.is_empty() {
        (!make.is_empty()).then_some(make.clone())
    } else if !first.is_empty() && !model.to_lowercase().starts_with(&first.to_lowercase()) {
        Some(format!("{first} {model}"))
    } else {
        Some(model)
    };

    let mut parts = Vec::new();
    if let Some(f) = exif.get_field(Tag::FocalLength, In::PRIMARY) {
        if let Value::Rational(r) = &f.value {
            if let Some(r) = r.first().filter(|r| r.denom != 0) {
                parts.push(format!("{:.0} mm", r.to_f64()));
            }
        }
    }
    if let Some(f) = exif.get_field(Tag::FNumber, In::PRIMARY) {
        if let Value::Rational(r) = &f.value {
            if let Some(r) = r.first().filter(|r| r.denom != 0) {
                parts.push(format!("f/{:.1}", r.to_f64()).replace(".0", ""));
            }
        }
    }
    if let Some(f) = exif.get_field(Tag::ExposureTime, In::PRIMARY) {
        if let Value::Rational(r) = &f.value {
            if let Some(r) = r.first().filter(|r| r.denom != 0 && r.num != 0) {
                let t = r.to_f64();
                parts.push(if t >= 1.0 { format!("{t:.1}s") } else { format!("1/{:.0}", 1.0 / t) });
            }
        }
    }
    if let Some(iso) = exif.get_field(Tag::PhotographicSensitivity, In::PRIMARY).and_then(|f| f.value.get_uint(0)) {
        parts.push(format!("ISO {iso}"));
    }
    if !parts.is_empty() {
        meta.exposure = Some(parts.join("  "));
    }
    meta
}

/// "2024-03-12 14:02:11" -> seconds since 1970 (as if UTC).
fn exif_secs(s: &str) -> Option<i64> {
    let d: Vec<i64> = s.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect();
    if d.len() < 5 || !(1..=12).contains(&d[1]) || !(1..=31).contains(&d[2]) || d[0] < 1900 {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let (y, m, day) = (d[0] - (d[1] <= 2) as i64, d[1], d[2]);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + d[3] * 3600 + d[4] * 60 + d.get(5).copied().unwrap_or(0))
}

/// "2024-03-12 14:02:11" -> "12 Mar 2024, 14:02"
fn pretty_exif_date(s: &str) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let digits: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.parse().ok())
        .collect();
    if digits.len() >= 5 && (1..=12).contains(&digits[1]) {
        format!("{} {} {}, {:02}:{:02}", digits[2], MONTHS[digits[1] as usize - 1], digits[0], digits[3], digits[4])
    } else {
        s.to_string()
    }
}
