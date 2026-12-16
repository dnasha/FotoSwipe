//! Lifetime statistics: what FotoSwipe has done for you, across every folder.
//!
//! Kept in memory behind a lock and written to `stats.json` in the data folder every few
//! decisions and on the big moments (applying, leaving a folder, closing the app).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::media::Kind;
use crate::session::{Action, data_dir, write_atomic};

pub const KINDS: [&str; 5] = ["Photos", "Videos", "Music", "Documents", "Other"];
/// Gaps between decisions longer than this count as a break, not as sorting time.
const MAX_GAP_SECS: f64 = 20.0;
/// A sitting needs this many files before its pace can be the best.
const BEST_PACE_MIN: u64 = 30;

#[derive(Serialize, Deserialize, Default, Clone, Copy)]
#[serde(default)]
pub struct Day {
    pub checked: u64,
    pub freed: u64,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Stats {
    /// Unix time of the first decision.
    pub since: i64,
    pub kept: u64,
    pub deleted: u64,
    pub favorites: u64,
    pub skipped: u64,
    pub undos: u64,
    /// Files checked (kept, deleted or favorited) per kind, in `KINDS` order.
    pub by_kind: [u64; 5],
    /// Items actually moved to the Recycle Bin, and the space that freed.
    pub recycled: u64,
    pub freed: u64,
    pub favorites_saved: u64,
    /// Folders you have sorted in (hashed paths, so no names are stored).
    pub folders: Vec<u64>,
    pub active_secs: f64,
    /// Files per minute in your fastest sitting.
    pub best_pace: f64,
    /// Local day number (days since 1970-01-01) → activity.
    pub days: BTreeMap<i64, Day>,
}

#[derive(Default)]
struct Live {
    last: Option<Instant>,
    run_checks: u64,
    run_secs: f64,
    dirty: u32,
}

static STATE: LazyLock<Mutex<(Stats, Live)>> = LazyLock::new(|| Mutex::new((load(), Live::default())));

fn file() -> std::path::PathBuf {
    data_dir().join("stats.json")
}

fn load() -> Stats {
    std::fs::read_to_string(file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn with<R>(f: impl FnOnce(&mut Stats, &mut Live) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let (s, l) = &mut *g;
    f(s, l)
}

pub fn snapshot() -> Stats {
    with(|s, _| s.clone())
}

pub fn kind_index(kind: Kind) -> usize {
    match kind {
        Kind::Image | Kind::Heif | Kind::Raw | Kind::Svg => 0,
        Kind::Video => 1,
        Kind::Audio => 2,
        Kind::Text | Kind::Pdf => 3,
        Kind::Other => 4,
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Today's local day number.
pub fn today() -> i64 {
    (now_unix() + crate::media::local_offset_secs()).div_euclid(86_400)
}

/// A day number as (year, month 1-12, day 1-31).
pub fn civil(day: i64) -> (i64, u32, u32) {
    // Howard Hinnant's days-to-civil.
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

pub fn format_day(day: i64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (y, m, d) = civil(day);
    format!("{d} {} {y}", MONTHS[(m - 1) as usize])
}

impl Stats {
    pub fn checked(&self) -> u64 {
        self.kept + self.deleted + self.favorites
    }

    /// (current streak, longest streak) in days with at least one file checked. The current
    /// streak survives until the end of today, so it isn't zero before your first swipe.
    pub fn streaks(&self) -> (u32, u32) {
        let mut longest = 0;
        let mut run = 0;
        let mut prev = None;
        for (&d, day) in &self.days {
            if day.checked == 0 {
                continue;
            }
            run = if prev == Some(d - 1) { run + 1 } else { 1 };
            longest = longest.max(run);
            prev = Some(d);
        }
        let today = today();
        let current = match prev {
            Some(p) if p >= today - 1 => run,
            _ => 0,
        };
        (current, longest)
    }

    pub fn best_day(&self) -> Option<(i64, u64)> {
        self.days.iter().filter(|(_, d)| d.checked > 0).max_by_key(|(_, d)| d.checked).map(|(&k, d)| (k, d.checked))
    }

    /// Files per minute over all sorting time.
    pub fn pace(&self) -> f64 {
        if self.active_secs < 30.0 { 0.0 } else { self.checked() as f64 / (self.active_secs / 60.0) }
    }
}

pub fn record_folder(root: &Path) {
    let key = root.to_string_lossy().to_lowercase();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    with(|s, l| {
        if !s.folders.contains(&h) {
            s.folders.push(h);
            l.dirty += 1;
        }
        // A new sitting starts for pace purposes.
        l.last = None;
        l.run_checks = 0;
        l.run_secs = 0.0;
    });
}

pub fn record_decide(kind: Kind, action: Action) {
    let save_now = with(|s, l| {
        if s.since == 0 {
            s.since = now_unix();
        }
        let now = Instant::now();
        if let Some(t) = l.last {
            let gap = now.duration_since(t).as_secs_f64().min(MAX_GAP_SECS);
            s.active_secs += gap;
            l.run_secs += gap;
        }
        l.last = Some(now);
        match action {
            Action::Keep => s.kept += 1,
            Action::Delete => s.deleted += 1,
            Action::Favorite => s.favorites += 1,
            Action::Skip => s.skipped += 1,
        }
        if action != Action::Skip {
            s.by_kind[kind_index(kind)] += 1;
            s.days.entry(today()).or_default().checked += 1;
            l.run_checks += 1;
            if l.run_checks >= BEST_PACE_MIN && l.run_secs > 1.0 {
                s.best_pace = s.best_pace.max(l.run_checks as f64 / (l.run_secs / 60.0));
            }
        }
        l.dirty += 1;
        l.dirty >= 20
    });
    if save_now {
        save();
    }
}

pub fn record_undo(kind: Kind, action: Action) {
    with(|s, l| {
        let dec = |v: &mut u64| *v = v.saturating_sub(1);
        match action {
            Action::Keep => dec(&mut s.kept),
            Action::Delete => dec(&mut s.deleted),
            Action::Favorite => dec(&mut s.favorites),
            Action::Skip => dec(&mut s.skipped),
        }
        if action != Action::Skip {
            dec(&mut s.by_kind[kind_index(kind)]);
            if let Some(d) = s.days.get_mut(&today()) {
                dec(&mut d.checked);
            }
            l.run_checks = l.run_checks.saturating_sub(1);
        }
        s.undos += 1;
        l.dirty += 1;
    });
}

pub fn record_commit(recycled: usize, freed: u64, favorites: usize) {
    with(|s, l| {
        s.recycled += recycled as u64;
        s.freed += freed;
        s.favorites_saved += favorites as u64;
        s.days.entry(today()).or_default().freed += freed;
        l.dirty += 1;
    });
    save();
}

/// Write the file if anything changed since the last save.
pub fn save() {
    let json = with(|s, l| {
        if l.dirty == 0 {
            return None;
        }
        l.dirty = 0;
        serde_json::to_string(s).ok()
    });
    if let Some(j) = json {
        if let Err(e) = write_atomic(&file(), &j) {
            eprintln!("stats save failed: {e}");
        }
    }
}

/// Forget everything (the file itself is removed with the rest of the app data).
pub fn reset() {
    with(|s, l| {
        *s = Stats::default();
        *l = Live::default();
    });
}

/// What "Clear app data" would remove: folders with saved progress and bytes on disk.
pub fn data_summary() -> (usize, u64) {
    fn walk(p: &Path, bytes: &mut u64, depth: u32) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() && depth < 4 => walk(&e.path(), bytes, depth + 1),
                Ok(t) if t.is_file() => *bytes += e.metadata().map_or(0, |m| m.len()),
                _ => {}
            }
        }
    }
    let dir = data_dir();
    // A folder has a snapshot (.json), a journal (.log), or both.
    let sessions = std::fs::read_dir(dir.join("sessions"))
        .map(|rd| rd.flatten().filter_map(|e| e.path().file_stem().map(|s| s.to_os_string())).collect::<std::collections::HashSet<_>>().len())
        .unwrap_or(0);
    let mut bytes = 0;
    for name in APP_DATA {
        let p = dir.join(name);
        if p.is_dir() {
            walk(&p, &mut bytes, 0);
        } else {
            bytes += std::fs::metadata(&p).map_or(0, |m| m.len());
        }
    }
    (sessions, bytes)
}

/// Everything FotoSwipe keeps in its data folder. Only these are deleted, never the folder's
/// other contents, in case `FOTOSWIPE_DATA_DIR` points somewhere shared.
pub const APP_DATA: [&str; 5] = ["sessions", "index", "thumbs", "settings.json", "stats.json"];

/// Delete all app data. Runs on the save thread, after any writes queued before it.
pub fn wipe_files() {
    // Let worker threads of the folder that was just closed finish their last write.
    std::thread::sleep(std::time::Duration::from_millis(400));
    let dir = data_dir();
    for name in APP_DATA {
        let p = dir.join(name);
        for attempt in 0..5 {
            let r = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            match r {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound && attempt < 4 => std::thread::sleep(std::time::Duration::from_millis(250)),
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!("couldn't remove {}: {e}", p.display()),
                _ => break,
            }
        }
    }
    // Leaves anything else alone: remove_dir only succeeds on an empty folder.
    let _ = std::fs::remove_dir(&dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_454), (2026, 1, 1));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn streaks() {
        let t = today();
        let mut s = Stats::default();
        for d in [t - 10, t - 9, t - 8, t - 2, t - 1, t] {
            s.days.insert(d, Day { checked: 3, freed: 0 });
        }
        assert_eq!(s.streaks(), (3, 3));
        s.days.insert(t - 7, Day { checked: 1, freed: 0 });
        assert_eq!(s.streaks(), (3, 4));
        s.days.remove(&t);
        s.days.remove(&(t - 1));
        assert_eq!(s.streaks(), (0, 4));
    }
}
