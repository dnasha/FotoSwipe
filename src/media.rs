//! Folder scanning and grouping of related files (RAW+JPEG, Live Photos, sidecars).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const FAVORITES_DIR: &str = "FotoSwipe Favorites";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Heif,
    Raw,
    Video,
    Audio,
    /// Plain text, code, Markdown, CSV.
    Text,
    Pdf,
    Svg,
    /// Anything else: shown with Explorer's preview or the file's icon.
    Other,
}

impl Kind {
    /// Photos get EXIF dates, sharpness and similarity analysis.
    pub fn is_photo(self) -> bool {
        matches!(self, Kind::Image | Kind::Heif | Kind::Raw)
    }

    /// Played by libmpv.
    pub fn is_playable(self) -> bool {
        matches!(self, Kind::Video | Kind::Audio)
    }

    /// Rendered pages and drawings: zoomable, re-rendered sharper when zoomed.
    pub fn is_document(self) -> bool {
        matches!(self, Kind::Text | Kind::Pdf | Kind::Svg)
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    /// Path relative to the session root, with forward slashes. Stable identity.
    pub rel: String,
    pub path: PathBuf,
    pub kind: Kind,
    /// Companion files that share the primary's fate (RAW twin, Live Photo clip, sidecars).
    pub linked: Vec<PathBuf>,
    /// Size of primary + linked files.
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl Item {
    pub fn name(&self) -> &str {
        self.path.file_name().and_then(|n| n.to_str()).unwrap_or(&self.rel)
    }

    /// File modification time as local "naive" seconds, comparable with EXIF dates.
    pub fn modified_local(&self) -> Option<i64> {
        let d = self.modified?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        Some(d.as_secs() as i64 + local_offset_secs())
    }

    pub fn is_live(&self) -> bool {
        self.kind != Kind::Video && self.live_clip().is_some()
    }

    /// The motion clip of a Live Photo.
    pub fn live_clip(&self) -> Option<&PathBuf> {
        self.linked.iter().find(|p| classify(&ext_of(p)) == Some(Kind::Video))
    }

    pub fn all_paths(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.path).chain(self.linked.iter())
    }

    /// Short labels for linked files, e.g. "+RAW", "+LIVE".
    pub fn linked_badges(&self) -> Vec<String> {
        let mut out = Vec::new();
        for p in &self.linked {
            let ext = ext_of(p);
            let label = match classify(&ext) {
                Some(Kind::Raw) => "RAW".to_string(),
                Some(Kind::Video) => "LIVE".to_string(),
                _ => ext.to_uppercase(),
            };
            if !out.contains(&label) {
                out.push(label);
            }
        }
        out
    }
}

const IMAGE_EXT: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "tif", "tiff", "webp", "jxr", "wdp", "jxl",
    "ico",
];
const HEIF_EXT: &[&str] = &["heic", "heif", "hif", "avif"];
const RAW_EXT: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "dng", "raf", "orf", "rw2", "pef",
    "srw", "x3f", "3fr", "erf", "kdc", "mrw", "mos", "iiq", "rwl",
];
const VIDEO_EXT: &[&str] = &[
    "mp4", "m4v", "mov", "avi", "mkv", "webm", "wmv", "mts", "m2ts", "ts", "3gp", "3g2", "mpg",
    "mpeg", "flv", "ogv", "vob",
];
const SIDECAR_EXT: &[&str] = &["xmp", "aae", "thm"];
const AUDIO_EXT: &[&str] = &["mp3", "m4a", "aac", "wav", "flac", "ogg", "oga", "opus", "wma", "aif", "aiff", "alac", "mka"];
const TEXT_EXT: &[&str] = &[
    "txt", "text", "md", "markdown", "log", "csv", "tsv", "json", "jsonl", "xml", "yaml", "yml", "toml", "ini", "cfg",
    "conf", "rs", "py", "js", "mjs", "ts", "jsx", "tsx", "c", "h", "cpp", "cc", "hpp", "cs", "java", "kt", "go", "rb",
    "php", "swift", "lua", "sh", "ps1", "psm1", "bat", "cmd", "sql", "html", "htm", "css", "scss", "srt", "vtt", "tex",
    "gitignore", "env", "nfo", "reg",
];
/// Never shown: OS bookkeeping, Office lock files, unfinished downloads.
const JUNK_NAMES: &[&str] = &["desktop.ini", "thumbs.db", "ehthumbs.db", ".ds_store", "icon\r"];
const JUNK_EXT: &[&str] = &["tmp", "crdownload", "part", "partial", "download", "lnk~"];

pub fn ext_of(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

pub fn classify(ext: &str) -> Option<Kind> {
    if IMAGE_EXT.contains(&ext) {
        Some(Kind::Image)
    } else if HEIF_EXT.contains(&ext) {
        Some(Kind::Heif)
    } else if RAW_EXT.contains(&ext) {
        Some(Kind::Raw)
    } else if VIDEO_EXT.contains(&ext) {
        Some(Kind::Video)
    } else {
        None
    }
}

/// Kind of a file that isn't a photo, video or sidecar (those group with each other by name).
/// `None` for files that are never shown.
pub fn classify_other(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let ext = ext_of(path);
    if JUNK_NAMES.contains(&name.as_str()) || name.starts_with("~$") || JUNK_EXT.contains(&ext.as_str()) {
        return None;
    }
    Some(if AUDIO_EXT.contains(&ext.as_str()) {
        Kind::Audio
    } else if ext == "pdf" {
        Kind::Pdf
    } else if ext == "svg" {
        Kind::Svg
    } else if TEXT_EXT.contains(&ext.as_str()) || (ext.is_empty() && name.starts_with('.')) {
        Kind::Text
    } else {
        Kind::Other
    })
}

/// Whether a file shows up at all (the folder watcher uses this to ignore noise).
pub fn is_wanted(path: &Path) -> bool {
    let ext = ext_of(path);
    classify(&ext).is_some() || is_sidecar(&ext) || classify_other(path).is_some()
}

#[cfg(windows)]
fn is_hidden(entry: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
    entry.metadata().is_ok_and(|m| m.file_attributes() & HIDDEN_OR_SYSTEM != 0)
}

fn is_sidecar(ext: &str) -> bool {
    SIDECAR_EXT.contains(&ext)
}

/// Lower number = better primary candidate.
fn primary_rank(kind: Kind) -> u8 {
    match kind {
        Kind::Image | Kind::Heif => 0,
        Kind::Raw => 1,
        Kind::Video => 2,
        _ => 3,
    }
}

/// Walk `root` and build the ordered list of items. Calls `progress` with file counts.
pub fn scan(root: &Path, recursive: bool, mut progress: impl FnMut(usize)) -> Vec<Item> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if ft.is_dir() {
                if recursive
                    && !name.starts_with('.')
                    && !name.starts_with('$')
                    && name != FAVORITES_DIR
                    && name != "System Volume Information"
                {
                    stack.push(path);
                }
            } else if ft.is_file() && !is_hidden(&entry) {
                files.push(path);
                if files.len() % 500 == 0 {
                    progress(files.len());
                }
            }
        }
    }
    progress(files.len());

    // Group by (directory, lowercase stem).
    let mut groups: HashMap<(PathBuf, String), Vec<PathBuf>> = HashMap::new();
    let mut items = Vec::new();
    for f in files {
        let ext = ext_of(&f);
        if classify(&ext).is_none() && !is_sidecar(&ext) {
            // Documents, music and other files stand alone: never paired with a photo by name.
            if let Some(kind) = classify_other(&f) {
                items.push(make_item(root, f, kind, Vec::new()));
            }
            continue;
        }
        let dir = f.parent().map(Path::to_path_buf).unwrap_or_default();
        let stem = f.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
        groups.entry((dir, stem)).or_default().push(f);
    }

    items.reserve(groups.len());
    for (_, mut paths) in groups {
        paths.sort();
        let media: Vec<(PathBuf, Kind)> = paths
            .iter()
            .filter_map(|p| classify(&ext_of(p)).map(|k| (p.clone(), k)))
            .collect();
        if media.is_empty() {
            continue; // orphan sidecars
        }
        let has_still = media.iter().any(|(_, k)| *k != Kind::Video);
        let videos = media.iter().filter(|(_, k)| *k == Kind::Video).count();

        // Two videos with the same stem (or images that aren't a pair) stay separate items.
        if !has_still && videos > 1 {
            for (p, k) in media {
                items.push(make_item(root, p, k, Vec::new()));
            }
            continue;
        }

        let (pi, _) = media
            .iter()
            .enumerate()
            .min_by_key(|(_, (_, k))| primary_rank(*k))
            .unwrap();
        let (primary, kind) = media[pi].clone();
        let linked: Vec<PathBuf> = paths.into_iter().filter(|p| *p != primary).collect();
        items.push(make_item(root, primary, kind, linked));
    }

    items.sort_by(|a, b| natural_cmp(&a.rel, &b.rel));
    items
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SortOrder {
    #[default]
    Name,
    Newest,
    Oldest,
    Largest,
}

/// Item ordering for a sort setting; ties fall back to the name.
/// `da`/`db` are dates taken (local seconds) when known; otherwise the file date is used.
pub fn compare(order: SortOrder, a: &Item, b: &Item, da: Option<i64>, db: Option<i64>) -> std::cmp::Ordering {
    let by_name = || natural_cmp(&a.rel, &b.rel);
    let (ta, tb) = (da.or_else(|| a.modified_local()), db.or_else(|| b.modified_local()));
    match order {
        SortOrder::Name => by_name(),
        SortOrder::Newest => tb.cmp(&ta).then_with(by_name),
        SortOrder::Oldest => ta.cmp(&tb).then_with(by_name),
        SortOrder::Largest => b.size.cmp(&a.size).then_with(by_name),
    }
}

/// Seconds between UTC and local time (local = utc + offset), standard time.
pub fn local_offset_secs() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(|| {
        use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        let mut tz = TIME_ZONE_INFORMATION::default();
        unsafe { GetTimeZoneInformation(&mut tz) };
        -(tz.Bias as i64) * 60
    })
}

/// Shared, swappable item list: grows when new files appear while the folder is open.
pub type SharedItems = std::sync::Arc<std::sync::RwLock<std::sync::Arc<Vec<Item>>>>;

fn make_item(root: &Path, path: PathBuf, kind: Kind, linked: Vec<PathBuf>) -> Item {
    let meta = std::fs::metadata(&path).ok();
    let mut size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    for l in &linked {
        size += std::fs::metadata(l).map(|m| m.len()).unwrap_or(0);
    }
    let rel = path
        .strip_prefix(root)
        .unwrap_or(&path)
        .to_string_lossy()
        .replace('\\', "/");
    Item { rel, path, kind, linked, size, modified: meta.and_then(|m| m.modified().ok()) }
}

/// Case-insensitive natural ordering ("img2" < "img10").
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    bi.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)).then(na.len().cmp(&nb.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural() {
        let mut v = vec!["img10.jpg", "IMG2.jpg", "img1.jpg", "a/img3.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a/img3.jpg", "img1.jpg", "IMG2.jpg", "img10.jpg"]);
    }

    #[test]
    fn grouping() {
        let dir = std::env::temp_dir().join(format!("fotoswipe_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["IMG_1.JPG", "IMG_1.CR2", "IMG_2.HEIC", "IMG_2.MOV", "IMG_2.AAE", "clip.mp4", "x.xmp", "notes.txt", "desktop.ini", "~$a.docx", "b.crdownload"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let items = scan(&dir, false, |_| {});
        let summary: Vec<(String, usize)> = items.iter().map(|i| (i.rel.clone(), i.linked.len())).collect();
        assert_eq!(summary, [("clip.mp4".into(), 0), ("IMG_1.JPG".into(), 1), ("IMG_2.HEIC".into(), 2), ("notes.txt".into(), 0)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
