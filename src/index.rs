//! Background metadata index: dates taken, perceptual hashes, sharpness, and a persistent
//! thumbnail cache. Results feed date sorting, filters, blur badges and similar-photo groups.
//!
//! Everything is cached per folder under `%LOCALAPPDATA%\FotoSwipe\index`, keyed by relative
//! path + size + mtime, so reopening a folder is instant and only new or changed files are read.
//! Analysis threads run below normal priority so swiping always wins the CPU.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::ColorImage;
use serde::{Deserialize, Serialize};

use crate::decode::{self, Decoder};
use crate::media::{Item, Kind, SharedItems};

/// Sharpness below this reads as "probably blurry". Calibrated on downscaled (≤512 px) images.
pub const BLUR_THRESHOLD: f32 = 22.0;
const ANALYSIS_SIDE: u32 = 512;
/// Bump when analysis changes so cached results are recomputed.
const VERSION: u8 = 2;
/// Luma standard deviation below this is a (nearly) blank frame: no meaningful hash or focus.
const FLAT_STDDEV: f32 = 6.0;
const THUMB_SIDE: usize = 256;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Info {
    /// Date taken (local seconds), from EXIF.
    #[serde(default)]
    pub taken: Option<i64>,
    /// 64-bit difference hash of the image.
    #[serde(default)]
    pub hash: Option<u64>,
    /// Focus measure; higher is sharper.
    #[serde(default)]
    pub sharp: Option<f32>,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Analysis ran (successfully or not); don't retry.
    #[serde(default)]
    pub analyzed: bool,
    #[serde(default)]
    pub v: u8,
}

impl Info {
    pub fn blurry(&self) -> bool {
        self.sharp.is_some_and(|s| s < BLUR_THRESHOLD)
    }
}

pub enum Update {
    /// EXIF dates for every item (phase 1, fast).
    Dates(Vec<(usize, Info)>),
    /// Analysis results.
    Analyzed(Vec<(usize, Info)>),
    /// Similar-photo groups (each sorted, ≥ 2 members).
    Groups(Vec<Vec<usize>>),
    Progress { done: usize, total: usize },
}

pub struct Index {
    rx: Receiver<Update>,
    add_tx: Sender<std::ops::Range<usize>>,
    stop: Arc<AtomicBool>,
}

impl Index {
    pub fn start(ctx: egui::Context, root: PathBuf, recursive: bool, items: SharedItems) -> Index {
        let (tx, rx) = unbounded();
        let (add_tx, add_rx) = unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::Builder::new()
            .name("index".into())
            .spawn(move || coordinator(ctx, root, recursive, items, tx, add_rx, s))
            .expect("spawn index");
        Index { rx, add_tx, stop }
    }

    /// New items were appended (folder changed while open).
    pub fn add(&self, range: std::ops::Range<usize>) {
        let _ = self.add_tx.send(range);
    }

    pub fn poll(&self) -> impl Iterator<Item = Update> + '_ {
        self.rx.try_iter()
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

// ---- cache files ----------------------------------------------------------------

#[derive(Serialize, Deserialize, Default)]
struct CacheFile {
    entries: HashMap<String, (u64, u64, Info)>,
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn mtime_secs(it: &Item) -> u64 {
    it.modified.and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

fn cache_file(root: &Path, recursive: bool) -> PathBuf {
    let key = format!("{}|{}", root.to_string_lossy().to_lowercase(), recursive);
    crate::session::data_dir().join("index").join(format!("{:016x}.json", fnv(&key)))
}

fn thumbs_dir() -> PathBuf {
    crate::session::data_dir().join("thumbs")
}

/// Where an item's cached thumbnail lives (changes whenever the file changes).
pub fn thumb_path(it: &Item) -> PathBuf {
    let key = format!("{}|{}|{}", it.path.to_string_lossy().to_lowercase(), it.size, mtime_secs(it));
    let h = fnv(&key);
    thumbs_dir().join(format!("{:02x}", h >> 56)).join(format!("{h:016x}.jpg"))
}

/// Save a thumbnail into the cache (best effort).
pub fn store_thumb(decoder: &Decoder, it: &Item, img: &ColorImage) {
    let path = thumb_path(it);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let small = decode::downscale(img, THUMB_SIDE);
    let _ = decoder.encode_jpeg(&small, &path);
}

/// Keep the thumbnail cache under ~1 GB by deleting the least recently written files.
fn prune_thumbs() {
    const MAX: u64 = 1 << 30;
    const TARGET: u64 = 800 << 20;
    let mut files = Vec::new();
    let mut total = 0u64;
    let Ok(dirs) = std::fs::read_dir(thumbs_dir()) else { return };
    for d in dirs.flatten() {
        let Ok(rd) = std::fs::read_dir(d.path()) else { continue };
        for f in rd.flatten() {
            if let Ok(m) = f.metadata() {
                total += m.len();
                files.push((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), f.path()));
            }
        }
    }
    if total <= MAX {
        return;
    }
    files.sort();
    for (_, len, path) in files {
        if total <= TARGET {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

// ---- the pipeline -----------------------------------------------------------

fn lower_priority() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn coordinator(
    ctx: egui::Context,
    root: PathBuf,
    recursive: bool,
    shared: SharedItems,
    tx: Sender<Update>,
    add_rx: Receiver<std::ops::Range<usize>>,
    stop: Arc<AtomicBool>,
) {
    lower_priority();
    let cfile = cache_file(&root, recursive);
    let mut cache: CacheFile = std::fs::read_to_string(&cfile).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let mut infos: Vec<Option<Info>> = Vec::new();
    let mut range = 0..shared.read().unwrap().len();
    std::thread::spawn(prune_thumbs);

    loop {
        let items = shared.read().unwrap().clone();
        infos.resize(items.len(), None);
        let send = |u: Update| {
            let _ = tx.send(u);
            ctx.request_repaint();
        };

        // Phase 1: cached entries, then EXIF dates for the rest (fast, parallel).
        let mut missing = Vec::new();
        for i in range.clone() {
            let it = &items[i];
            match cache.entries.get(&it.rel) {
                Some((size, mtime, info)) if *size == it.size && *mtime == mtime_secs(it) => infos[i] = Some(*info),
                _ => missing.push(i),
            }
        }
        let exif: Vec<(usize, Info)> = parallel_map(&missing, 4, &stop, |i| {
            let it = &items[i];
            let mut info = Info::default();
            if it.kind.is_photo() {
                let m = decode::read_exif(&it.path);
                info.taken = m.taken_secs;
            }
            info
        });
        for (i, info) in &exif {
            infos[*i] = Some(*info);
        }
        send(Update::Dates(range.clone().filter_map(|i| infos[i].map(|f| (i, f))).collect()));
        if stop.load(Ordering::SeqCst) {
            return;
        }

        // Phase 2: decode small, hash, measure sharpness, cache a thumbnail.
        let todo: Vec<usize> = range.clone().filter(|&i| !infos[i].is_some_and(|f| f.analyzed && f.v == VERSION)).collect();
        let total = todo.len();
        if total > 0 {
            send(Update::Progress { done: 0, total });
        }
        let (rtx, rrx) = unbounded::<(usize, Info)>();
        let next = Arc::new(AtomicUsize::new(0));
        let todo = Arc::new(todo);
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).saturating_sub(2).clamp(1, 4);
        let mut handles = Vec::new();
        for _ in 0..workers.min(total.max(1)) {
            let (todo, next, rtx, items, stop) = (todo.clone(), next.clone(), rtx.clone(), items.clone(), stop.clone());
            let base: Vec<Option<Info>> = todo.iter().map(|&i| infos[i]).collect();
            handles.push(std::thread::spawn(move || {
                lower_priority();
                decode::com_init();
                let Ok(decoder) = Decoder::new() else { return };
                loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    if n >= todo.len() || stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let i = todo[n];
                    let info = analyze(&decoder, &items[i], base[n].unwrap_or_default());
                    if rtx.send((i, info)).is_err() {
                        return;
                    }
                }
            }));
        }
        drop(rtx);
        let mut batch = Vec::new();
        let mut done = 0;
        let mut last_send = Instant::now();
        let mut last_save = Instant::now();
        let mut last_group = Instant::now();
        loop {
            let msg = rrx.recv_timeout(Duration::from_millis(250));
            let finished = matches!(msg, Err(crossbeam_channel::RecvTimeoutError::Disconnected));
            if let Ok((i, info)) = msg {
                infos[i] = Some(info);
                batch.push((i, info));
                done += 1;
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if !batch.is_empty() && (finished || last_send.elapsed() > Duration::from_millis(300)) {
                send(Update::Analyzed(std::mem::take(&mut batch)));
                send(Update::Progress { done, total });
                last_send = Instant::now();
            }
            if finished || last_group.elapsed() > Duration::from_secs(4) {
                send(Update::Groups(group(&items, &infos)));
                last_group = Instant::now();
            }
            if finished || last_save.elapsed() > Duration::from_secs(20) {
                save_cache(&cfile, &mut cache, &items, &infos);
                last_save = Instant::now();
            }
            if finished {
                break;
            }
        }
        for h in handles {
            let _ = h.join();
        }
        if stop.load(Ordering::SeqCst) {
            save_cache(&cfile, &mut cache, &items, &infos);
            return;
        }

        // Wait for more items (folder changed) or shutdown.
        loop {
            match add_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(r) => {
                    range = r;
                    break;
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) if !stop.load(Ordering::SeqCst) => continue,
                _ => return,
            }
        }
    }
}

fn save_cache(path: &Path, cache: &mut CacheFile, items: &[Item], infos: &[Option<Info>]) {
    for (it, info) in items.iter().zip(infos) {
        if let Some(info) = info {
            cache.entries.insert(it.rel.clone(), (it.size, mtime_secs(it), *info));
        }
    }
    if let Ok(json) = serde_json::to_string(cache) {
        let _ = crate::session::write_atomic(path, &json);
    }
}

/// Run `f` over `input` on `threads` threads, keeping (index, result) pairs.
fn parallel_map<R: Send>(input: &[usize], threads: usize, stop: &AtomicBool, f: impl Fn(usize) -> R + Sync) -> Vec<(usize, R)> {
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::with_capacity(input.len()));
    std::thread::scope(|s| {
        for _ in 0..threads.min(input.len()).max(1) {
            s.spawn(|| {
                lower_priority();
                loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    if n >= input.len() || stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let r = f(input[n]);
                    out.lock().unwrap().push((input[n], r));
                }
            });
        }
    });
    out.into_inner().unwrap()
}

fn analyze(decoder: &Decoder, it: &Item, mut info: Info) -> Info {
    info.analyzed = true;
    info.v = VERSION;
    info.hash = None;
    info.sharp = None;
    if it.kind == Kind::Video {
        // Videos: just cache the poster thumbnail for the review grid.
        if !thumb_path(it).exists() {
            if let Ok(img) = decode::shell_thumbnail(&it.path, THUMB_SIDE as u32, true) {
                store_thumb(decoder, it, &img);
            }
        }
        return info;
    }
    if !it.kind.is_photo() {
        // Documents, music and other files: no photo analysis; thumbnails render on demand.
        return info;
    }
    let Ok(d) = decoder.decode_still(&it.path, it.kind, (ANALYSIS_SIDE, ANALYSIS_SIDE)) else { return info };
    info.width = d.meta.width;
    info.height = d.meta.height;
    if info.taken.is_none() {
        info.taken = d.meta.taken_secs;
    }
    // Blank frames (lens cap, pocket shots, solid fills) all look alike and have nothing to focus on.
    if stddev(&luma(&d.image)) >= FLAT_STDDEV {
        info.hash = Some(dhash(&d.image));
        info.sharp = Some(sharpness(&d.image));
    }
    if !thumb_path(it).exists() {
        store_thumb(decoder, it, &d.image);
    }
    info
}

fn stddev(v: &[f32]) -> f32 {
    let n = v.len().max(1) as f64;
    let mean = v.iter().map(|&x| x as f64).sum::<f64>() / n;
    (v.iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() / n).sqrt() as f32
}

fn luma(img: &ColorImage) -> Vec<f32> {
    img.pixels().iter().map(|p| 0.299 * p.r() as f32 + 0.587 * p.g() as f32 + 0.114 * p.b() as f32).collect()
}

/// Difference hash: 9×8 grayscale, one bit per horizontal neighbour comparison.
pub fn dhash(img: &ColorImage) -> u64 {
    let [w, h] = img.resolution();
    let l = luma(img);
    let mut cells = [[0f32; 9]; 8];
    for (cy, row) in cells.iter_mut().enumerate() {
        let (y0, y1) = (cy * h / 8, ((cy + 1) * h / 8).max(cy * h / 8 + 1));
        for (cx, cell) in row.iter_mut().enumerate() {
            let (x0, x1) = (cx * w / 9, ((cx + 1) * w / 9).max(cx * w / 9 + 1));
            let mut sum = 0.0;
            for y in y0..y1.min(h) {
                for x in x0..x1.min(w) {
                    sum += l[y * w + x];
                }
            }
            *cell = sum / ((y1 - y0) * (x1 - x0)).max(1) as f32;
        }
    }
    let mut bits = 0u64;
    for row in &cells {
        for x in 0..8 {
            bits = (bits << 1) | (row[x] < row[x + 1]) as u64;
        }
    }
    bits
}

/// Focus measure: variance of the Laplacian, taken over a 4×4 grid of tiles and summarized by
/// the second-sharpest tile. A photo is sharp if *something* in it is in focus, so bokeh and
/// plain skies don't count against it, and one noisy tile can't fake sharpness.
pub fn sharpness(img: &ColorImage) -> f32 {
    let [w, h] = img.resolution();
    if w < 16 || h < 16 {
        return f32::MAX;
    }
    let l = luma(img);
    const G: usize = 4;
    let mut tiles = Vec::with_capacity(G * G);
    for ty in 0..G {
        for tx in 0..G {
            let (x0, x1) = ((tx * w / G).max(1), ((tx + 1) * w / G).min(w - 1));
            let (y0, y1) = ((ty * h / G).max(1), ((ty + 1) * h / G).min(h - 1));
            let (mut sum, mut sq, mut n) = (0f64, 0f64, 0f64);
            for y in y0..y1 {
                for x in x0..x1 {
                    let c = l[y * w + x];
                    let v = (l[y * w + x - 1] + l[y * w + x + 1] + l[(y - 1) * w + x] + l[(y + 1) * w + x] - 4.0 * c) as f64;
                    sum += v;
                    sq += v * v;
                    n += 1.0;
                }
            }
            if n > 0.0 {
                let mean = sum / n;
                tiles.push((sq / n - mean * mean) as f32);
            }
        }
    }
    tiles.sort_by(|a, b| b.total_cmp(a));
    tiles.get(1).copied().unwrap_or(0.0).sqrt()
}

fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Union similar photos: near-duplicates anywhere, looser matches when taken close together.
pub fn group(items: &[Item], infos: &[Option<Info>]) -> Vec<Vec<usize>> {
    struct C {
        i: usize,
        hash: u64,
        t: Option<i64>,
        aspect: f32,
    }
    let mut cands: Vec<C> = Vec::new();
    for (i, (it, info)) in items.iter().zip(infos).enumerate() {
        let Some(info) = info else { continue };
        let (Some(hash), true) = (info.hash, it.kind.is_photo()) else { continue };
        let aspect = if info.height > 0 { info.width as f32 / info.height as f32 } else { 0.0 };
        cands.push(C { i, hash, t: info.taken.or_else(|| it.modified_local()), aspect });
    }
    let n = cands.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    // Join two photos' groups only if each is also close to the other group's anchor photo,
    // so a long chain of small differences can't snowball into one giant group.
    let union = |p: &mut Vec<usize>, cands: &[C], a: usize, b: usize, limit: u32| {
        let (ra, rb) = (find(p, a), find(p, b));
        if ra != rb && hamming(cands[ra].hash, cands[b].hash) <= limit && hamming(cands[rb].hash, cands[a].hash) <= limit {
            p[ra.max(rb)] = ra.min(rb);
        }
    };
    let same_shape = |a: &C, b: &C| (a.aspect - b.aspect).abs() < 0.03;

    // Close in time: bursts and retakes.
    let mut by_time: Vec<usize> = (0..n).filter(|&k| cands[k].t.is_some()).collect();
    by_time.sort_by_key(|&k| cands[k].t);
    for (a_pos, &a) in by_time.iter().enumerate() {
        let ta = cands[a].t.unwrap();
        for &b in &by_time[a_pos + 1..] {
            let dt = cands[b].t.unwrap() - ta;
            if dt > 120 {
                break;
            }
            let d = hamming(cands[a].hash, cands[b].hash);
            if same_shape(&cands[a], &cands[b]) && (d <= 6 || (d <= 10 && dt <= 10)) {
                union(&mut parent, &cands, a, b, 12);
            }
        }
    }
    // Anywhere: near-identical copies (resaved, resized, duplicated folders).
    if n <= 60_000 {
        for a in 0..n {
            for b in a + 1..n {
                if hamming(cands[a].hash, cands[b].hash) <= 2 && same_shape(&cands[a], &cands[b]) {
                    union(&mut parent, &cands, a, b, 4);
                }
            }
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for k in 0..n {
        let r = find(&mut parent, k);
        groups.entry(r).or_default().push(cands[k].i);
    }
    let mut out: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() > 1).collect();
    for g in &mut out {
        g.sort_unstable();
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Color32;

    fn pattern(w: usize, h: usize, shift: usize, blur: bool) -> ColorImage {
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let v = if ((x + shift) / 8 + y / 8) % 2 == 0 { 230 } else { 20 };
                px.push(Color32::from_gray(v));
            }
        }
        let mut img = ColorImage::new([w, h], px);
        if blur {
            for _ in 0..6 {
                img = box_blur(&img);
            }
        }
        img
    }

    fn box_blur(img: &ColorImage) -> ColorImage {
        let [w, h] = img.resolution();
        let mut out = img.pixels().to_vec();
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let mut s = 0u32;
                for dy in 0..3 {
                    for dx in 0..3 {
                        s += img.pixels()[(y + dy - 1) * w + x + dx - 1].r() as u32;
                    }
                }
                out[y * w + x] = Color32::from_gray((s / 9) as u8);
            }
        }
        ColorImage::new([w, h], out)
    }

    #[test]
    fn sharp_vs_blurry() {
        let sharp = sharpness(&pattern(400, 300, 0, false));
        let soft = sharpness(&pattern(400, 300, 0, true));
        assert!(sharp > BLUR_THRESHOLD * 2.0, "sharp {sharp}");
        assert!(soft < sharp / 3.0, "soft {soft} sharp {sharp}");
    }

    fn scene(w: usize, h: usize, phase: f32) -> ColorImage {
        let px = (0..w * h)
            .map(|k| {
                let (x, y) = ((k % w) as f32 / w as f32, (k / w) as f32 / h as f32);
                let v = 128.0 + 60.0 * (x * 7.0 + phase).sin() + 50.0 * (y * 5.0 + phase * 2.0).cos();
                Color32::from_gray(v.clamp(0.0, 255.0) as u8)
            })
            .collect();
        ColorImage::new([w, h], px)
    }

    #[test]
    fn hash_similarity() {
        let a = dhash(&scene(400, 300, 0.0));
        let resized = dhash(&scene(200, 150, 0.0));
        let softened = dhash(&box_blur(&box_blur(&scene(400, 300, 0.0))));
        let other = dhash(&scene(400, 300, 2.5));
        assert!(hamming(a, resized) <= 3, "resized {}", hamming(a, resized));
        assert!(hamming(a, softened) <= 3, "softened {}", hamming(a, softened));
        assert!(hamming(a, other) > 16, "other {}", hamming(a, other));
    }

    #[test]
    fn groups_do_not_chain_and_skip_flat() {
        use std::path::PathBuf;
        let item = |n: usize| Item { rel: format!("{n}.jpg"), path: PathBuf::from(format!("{n}.jpg")), kind: Kind::Image, linked: vec![], size: 1, modified: None };
        // A drifting chain: each photo 5 bits from the previous, one second apart.
        let mut infos = Vec::new();
        let mut h: u64 = 0;
        for n in 0..10 {
            infos.push(Some(Info { taken: Some(1000 + n as i64), hash: Some(h), width: 4, height: 3, analyzed: true, ..Default::default() }));
            h ^= 0b11111 << (n * 5);
        }
        // Two blank frames have no hash and must not group.
        infos.push(Some(Info { taken: Some(2000), width: 4, height: 3, analyzed: true, ..Default::default() }));
        infos.push(Some(Info { taken: Some(2001), width: 4, height: 3, analyzed: true, ..Default::default() }));
        let items: Vec<Item> = (0..infos.len()).map(item).collect();
        let groups = group(&items, &infos);
        assert!(groups.iter().all(|g| g.len() <= 4), "{groups:?}");
        assert!(groups.iter().all(|g| !g.contains(&10) && !g.contains(&11)));
        assert!(!groups.is_empty());
    }
}
