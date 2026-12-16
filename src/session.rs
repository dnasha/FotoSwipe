//! Swipe session state: the pending queue, decisions, unlimited undo, stats and persistence.
//!
//! Nothing here touches the user's files. Decisions are only applied by `commit.rs`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::media::{Item, SortOrder};


#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Keep,
    Delete,
    Favorite,
    Skip,
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    item: usize,
    action: Action,
    prev: Option<Action>,
    /// Entries sharing a batch are undone together (e.g. a whole similar-photo group).
    batch: u32,
}

/// One change to the session, as written to the append-only journal.
/// Items are identified by their relative path so the journal survives re-scans.
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Op {
    /// decide: item, action, previous decision, batch
    D(String, Action, Option<Action>, u32),
    /// undo the last batch
    U,
    /// set (or clear) a decision without history (review screen)
    S(String, Option<Action>),
    /// forget everything ("start over")
    X,
    /// items applied to disk and gone; history cleared
    F(Vec<String>),
    /// items deleted or renamed outside the app; history for them dropped
    G(Vec<String>),
}

/// Decisions and history keyed by relative path; what a session file + journal describe.
#[derive(Default)]
struct Replay {
    decisions: HashMap<String, Action>,
    history: Vec<(String, Action, Option<Action>, u32)>,
    total: usize,
    seq: u64,
}

impl Replay {
    fn apply(&mut self, op: Op) {
        match op {
            Op::D(rel, a, prev, batch) => {
                self.decisions.insert(rel.clone(), a);
                self.history.push((rel, a, prev, batch));
            }
            Op::U => {
                let Some(batch) = self.history.last().map(|h| h.3) else { return };
                while self.history.last().is_some_and(|h| h.3 == batch) {
                    let (rel, _, prev, _) = self.history.pop().unwrap();
                    match prev {
                        Some(p) => self.decisions.insert(rel, p),
                        None => self.decisions.remove(&rel),
                    };
                }
            }
            Op::S(rel, a) => match a {
                Some(a) => {
                    self.decisions.insert(rel, a);
                }
                None => {
                    self.decisions.remove(&rel);
                }
            },
            Op::X => {
                self.decisions.clear();
                self.history.clear();
            }
            Op::F(rels) => {
                for r in rels {
                    self.decisions.remove(&r);
                }
                self.history.clear();
            }
            Op::G(rels) => {
                let set: std::collections::HashSet<String> = rels.into_iter().collect();
                self.decisions.retain(|r, _| !set.contains(r));
                self.history.retain(|h| !set.contains(&h.0));
            }
        }
    }

    /// Snapshot, then every journal line written after it.
    fn load(root: &Path, recursive: bool) -> Option<Replay> {
        let file = session_file(root, recursive);
        let mut r = Replay::default();
        let mut found = false;
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Ok(saved) = serde_json::from_str::<Saved>(&text) {
                found = true;
                r.total = saved.total;
                r.seq = saved.seq;
                r.decisions = saved.decisions.into_iter().collect();
                r.history = saved.history;
            }
        }
        if let Ok(text) = std::fs::read_to_string(file.with_extension("log")) {
            found = true;
            // A torn last line (crash mid-write) just fails to parse and is skipped.
            for line in text.lines() {
                if let Ok((seq, op)) = serde_json::from_str::<(u64, Op)>(line) {
                    if seq > r.seq {
                        r.seq = seq;
                        r.apply(op);
                    }
                }
            }
        }
        found.then_some(r)
    }
}

/// Work for the background writer. Processed strictly in order.
pub enum SaveMsg {
    Append { log: PathBuf, lines: String },
    Snapshot { file: PathBuf, json: String, log: PathBuf },
    /// Delete all app data ("Clear app data"), after everything queued before it.
    Wipe,
}

impl SaveMsg {
    pub fn write(self) -> std::io::Result<()> {
        match self {
            SaveMsg::Append { log, lines } => {
                use std::io::Write;
                if let Some(dir) = log.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
                f.write_all(lines.as_bytes())
            }
            SaveMsg::Snapshot { file, json, log } => {
                write_atomic(&file, &json)?;
                // Everything in the journal is now part of the snapshot.
                match std::fs::remove_file(log) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                }
            }
            SaveMsg::Wipe => {
                crate::stats::wipe_files();
                Ok(())
            }
        }
    }
}

/// Journal entries before the session compacts itself into a fresh snapshot.
const COMPACT_AFTER: usize = 5000;

pub struct Session {
    pub root: PathBuf,
    pub recursive: bool,
    pub items: std::sync::Arc<Vec<Item>>,
    /// Pending items in swipe order (skipped ones at the back).
    pub queue: VecDeque<usize>,
    pub decisions: HashMap<usize, Action>,
    /// Items gone from disk (applied this run, or removed outside the app).
    committed: std::collections::HashSet<usize>,
    history: Vec<HistoryEntry>,
    next_batch: u32,
    /// Timestamps of recent decisions, for pace/ETA.
    recent: VecDeque<Instant>,
    /// Active filter: only items with `true` are shown. `None` shows everything.
    mask: Option<Vec<bool>>,
    seq: u64,
    journal: String,
    journal_len: usize,
}

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub total: usize,
    pub done: usize,
    pub keep: usize,
    pub delete: usize,
    pub favorite: usize,
    pub skip: usize,
    pub delete_bytes: u64,
}

impl Session {
    pub fn new(root: PathBuf, recursive: bool, items: Vec<Item>) -> Self {
        let mut s = Session {
            root,
            recursive,
            queue: (0..items.len()).collect(),
            items: std::sync::Arc::new(items),
            decisions: HashMap::new(),
            committed: Default::default(),
            history: Vec::new(),
            next_batch: 1,
            recent: VecDeque::new(),
            mask: None,
            seq: 0,
            journal: String::new(),
            journal_len: 0,
        };
        s.restore();
        s
    }

    fn passes(&self, i: usize) -> bool {
        self.mask.as_ref().is_none_or(|m| m.get(i).copied().unwrap_or(true))
    }

    /// Pending items that pass the filter, in swipe order.
    pub fn upcoming(&self) -> impl Iterator<Item = usize> + '_ {
        self.queue.iter().copied().filter(|&i| self.passes(i))
    }

    pub fn current(&self) -> Option<usize> {
        self.upcoming().next()
    }

    pub fn set_filter(&mut self, mask: Option<Vec<bool>>) {
        self.mask = mask;
    }

    /// Items worth having decoded right now, in priority order.
    pub fn wanted(&self, ahead: usize, behind: usize) -> Vec<usize> {
        let mut v: Vec<usize> = self.upcoming().take(ahead + 1).collect();
        for h in self.history.iter().rev().take(behind) {
            if !v.contains(&h.item) {
                v.push(h.item);
            }
        }
        v
    }

    fn log(&mut self, op: Op) {
        self.seq += 1;
        if let Ok(line) = serde_json::to_string(&(self.seq, &op)) {
            self.journal.push_str(&line);
            self.journal.push('\n');
            self.journal_len += 1;
        }
    }

    pub fn decide(&mut self, action: Action) -> Option<usize> {
        let item = self.current()?;
        let batch = self.next_batch;
        self.next_batch += 1;
        self.decide_item(item, action, batch);
        if action == Action::Skip {
            self.queue.push_back(item);
        }
        self.tick();
        Some(item)
    }

    /// Decide several items as one undoable step (similar-photo groups).
    pub fn decide_many(&mut self, picks: &[(usize, Action)]) {
        if picks.is_empty() {
            return;
        }
        let batch = self.next_batch;
        self.next_batch += 1;
        for &(item, action) in picks {
            self.decide_item(item, action, batch);
        }
        for &(item, action) in picks {
            if action == Action::Skip {
                self.queue.push_back(item);
            }
        }
        self.tick();
    }

    fn decide_item(&mut self, item: usize, action: Action, batch: u32) {
        if let Some(pos) = self.queue.iter().position(|&i| i == item) {
            self.queue.remove(pos);
        }
        let prev = self.decisions.insert(item, action);
        self.history.push(HistoryEntry { item, action, prev, batch });
        let rel = self.items[item].rel.clone();
        self.log(Op::D(rel, action, prev, batch));
    }

    fn tick(&mut self) {
        self.recent.push_back(Instant::now());
        if self.recent.len() > 30 {
            self.recent.pop_front();
        }
    }

    /// Undo the last step. Returns the items brought back (first = the card now on screen)
    /// and the action that was undone.
    pub fn undo(&mut self) -> Option<(Vec<usize>, Action)> {
        let batch = self.history.last()?.batch;
        let mut restored = Vec::new();
        let mut action = Action::Keep;
        while self.history.last().is_some_and(|h| h.batch == batch) {
            let h = self.history.pop().unwrap();
            if h.action == Action::Skip {
                if let Some(pos) = self.queue.iter().rposition(|&i| i == h.item) {
                    self.queue.remove(pos);
                }
            }
            match h.prev {
                Some(p) => self.decisions.insert(h.item, p),
                None => self.decisions.remove(&h.item),
            };
            self.queue.push_front(h.item);
            restored.push(h.item);
            action = h.action;
        }
        restored.reverse();
        self.recent.pop_back();
        self.log(Op::U);
        Some((restored, action))
    }

    /// The decisions the next undo would take back.
    pub fn last_batch(&self) -> Vec<(usize, Action)> {
        let Some(batch) = self.history.last().map(|h| h.batch) else { return Vec::new() };
        self.history.iter().rev().take_while(|h| h.batch == batch).map(|h| (h.item, h.action)).collect()
    }

    pub fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    /// Re-order what's still pending (skipped items stay at the end). The card on screen stays put.
    pub fn resort(&mut self, order: SortOrder, dates: &[Option<i64>]) {
        let items = self.items.clone();
        let front = self.current();
        let (mut pending, skipped): (Vec<usize>, Vec<usize>) = self
            .queue
            .iter()
            .filter(|&&i| Some(i) != front)
            .partition(|i| self.decisions.get(i) != Some(&Action::Skip));
        let date = |i: usize| dates.get(i).copied().flatten();
        pending.sort_by(|&a, &b| crate::media::compare(order, &items[a], &items[b], date(a), date(b)));
        self.queue = front.into_iter().chain(pending).chain(skipped).collect();
    }

    /// Forget every decision for this folder ("Start over").
    pub fn reset(&mut self) {
        self.decisions.clear();
        self.history.clear();
        self.recent.clear();
        let mut q: Vec<usize> = (0..self.items.len()).filter(|i| !self.committed.contains(i)).collect();
        q.sort_unstable();
        self.queue = q.into_iter().collect();
        self.log(Op::X);
    }

    /// Change a decision from the review screen (e.g. rescue a deleted photo).
    pub fn set_decision(&mut self, item: usize, action: Action) {
        self.decisions.insert(item, action);
        let rel = self.items[item].rel.clone();
        self.log(Op::S(rel, Some(action)));
    }

    pub fn stats(&self) -> Stats {
        let mut s = Stats { total: self.items.len() - self.committed.len(), ..Default::default() };
        for (&i, &a) in &self.decisions {
            match a {
                Action::Keep => s.keep += 1,
                Action::Delete => {
                    s.delete += 1;
                    s.delete_bytes += self.items[i].size;
                }
                Action::Favorite => s.favorite += 1,
                Action::Skip => s.skip += 1,
            }
        }
        s.done = s.keep + s.delete + s.favorite;
        s
    }

    /// Decisions per minute over the recent window.
    pub fn pace(&self) -> Option<f32> {
        if self.recent.len() < 5 {
            return None;
        }
        let span = self.recent.back()?.duration_since(*self.recent.front()?).as_secs_f32();
        (span > 1.0).then(|| (self.recent.len() - 1) as f32 / span * 60.0)
    }

    pub fn items_with(&self, action: Action) -> Vec<usize> {
        let mut v: Vec<usize> =
            self.decisions.iter().filter(|(_, a)| **a == action).map(|(i, _)| *i).collect();
        v.sort_unstable();
        v
    }

    pub fn is_gone(&self, i: usize) -> bool {
        self.committed.contains(&i)
    }

    /// Items that left the disk (applied, or deleted outside the app) leave the session.
    /// Kept items stay recorded so reopening the folder only shows new photos.
    pub fn forget_deleted(&mut self, removed: &[usize]) {
        if removed.is_empty() {
            return;
        }
        for i in removed {
            self.decisions.remove(i);
            self.committed.insert(*i);
        }
        let set: std::collections::HashSet<usize> = removed.iter().copied().collect();
        self.queue.retain(|i| !set.contains(i));
        self.history.clear();
        let rels = removed.iter().map(|&i| self.items[i].rel.clone()).collect();
        self.log(Op::F(rels));
    }

    /// Files vanished outside the app: drop them without disturbing undo for everything else.
    pub fn mark_gone(&mut self, gone: &[usize]) {
        if gone.is_empty() {
            return;
        }
        let set: std::collections::HashSet<usize> = gone.iter().copied().collect();
        for i in gone {
            self.decisions.remove(i);
            self.committed.insert(*i);
        }
        self.queue.retain(|i| !set.contains(i));
        self.history.retain(|h| !set.contains(&h.item));
        let rels = gone.iter().map(|&i| self.items[i].rel.clone()).collect();
        self.log(Op::G(rels));
    }

    /// New files appeared in the folder: append them as undecided items.
    pub fn add_items(&mut self, new: Vec<Item>) -> std::ops::Range<usize> {
        let start = self.items.len();
        let mut all = (*self.items).clone();
        all.extend(new);
        let end = all.len();
        self.items = std::sync::Arc::new(all);
        // Before the skipped ones, after everything else still pending.
        let first_skipped = self.queue.iter().position(|i| self.decisions.get(i) == Some(&Action::Skip));
        let at = first_skipped.unwrap_or(self.queue.len());
        for (n, i) in (start..end).enumerate() {
            self.queue.insert(at + n, i);
        }
        if let Some(m) = &mut self.mask {
            m.resize(end, true);
        }
        start..end
    }

    // ---- persistence -------------------------------------------------------

    fn file(&self) -> PathBuf {
        session_file(&self.root, self.recursive)
    }

    /// New journal lines to append, if any. Cheap: called every frame.
    pub fn take_journal(&mut self) -> Option<SaveMsg> {
        if self.journal.is_empty() {
            return None;
        }
        if self.journal_len > COMPACT_AFTER {
            return Some(self.snapshot());
        }
        Some(SaveMsg::Append { log: self.file().with_extension("log"), lines: std::mem::take(&mut self.journal) })
    }

    /// Full state, replacing the snapshot and clearing the journal.
    pub fn snapshot(&mut self) -> SaveMsg {
        self.journal.clear();
        self.journal_len = 0;
        let rel = |i: usize| self.items[i].rel.clone();
        let saved = Saved {
            root: self.root.to_string_lossy().into_owned(),
            recursive: self.recursive,
            updated: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            total: self.items.len() - self.committed.len(),
            seq: self.seq,
            decisions: self.decisions.iter().map(|(&i, &a)| (rel(i), a)).collect(),
            history: self.history.iter().map(|h| (rel(h.item), h.action, h.prev, h.batch)).collect(),
        };
        let file = self.file();
        SaveMsg::Snapshot { log: file.with_extension("log"), file, json: serde_json::to_string(&saved).unwrap_or_default() }
    }

    fn restore(&mut self) {
        let Some(r) = Replay::load(&self.root, self.recursive) else { return };
        self.seq = r.seq;
        let index: HashMap<&str, usize> =
            self.items.iter().enumerate().map(|(i, it)| (it.rel.as_str(), i)).collect();
        for (rel, a) in &r.decisions {
            if let Some(&i) = index.get(rel.as_str()) {
                self.decisions.insert(i, *a);
            }
        }
        for (rel, action, prev, batch) in &r.history {
            if let Some(&i) = index.get(rel.as_str()) {
                self.history.push(HistoryEntry { item: i, action: *action, prev: *prev, batch: *batch });
            }
        }
        self.next_batch = self.history.iter().map(|h| h.batch).max().unwrap_or(0) + 1;
        // Undecided first (in order), then skipped ones.
        let undecided = (0..self.items.len()).filter(|i| !self.decisions.contains_key(i));
        let skipped = (0..self.items.len()).filter(|i| self.decisions.get(i) == Some(&Action::Skip));
        self.queue = undecided.chain(skipped).collect();
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    root: String,
    recursive: bool,
    updated: u64,
    total: usize,
    #[serde(default)]
    seq: u64,
    decisions: Vec<(String, Action)>,
    #[serde(deserialize_with = "history_compat")]
    history: Vec<(String, Action, Option<Action>, u32)>,
}

/// Sessions saved before batches existed stored 3-tuples; give each entry its own batch.
fn history_compat<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(String, Action, Option<Action>, u32)>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum H {
        New(String, Action, Option<Action>, u32),
        Old(String, Action, Option<Action>),
    }
    let v: Vec<H> = Vec::deserialize(d)?;
    Ok(v.into_iter()
        .enumerate()
        .map(|(n, h)| match h {
            H::New(a, b, c, d) => (a, b, c, d),
            H::Old(a, b, c) => (a, b, c, n as u32 + 1),
        })
        .collect())
}

pub fn data_dir() -> PathBuf {
    // For testing: keep a separate set of data (and "Clear app data" only touches that).
    if let Some(d) = std::env::var_os("FOTOSWIPE_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("FotoSwipe")
}

fn session_file(root: &Path, recursive: bool) -> PathBuf {
    let key = format!("{}|{}", root.to_string_lossy().to_lowercase(), recursive);
    // FNV-1a: stable across runs and Rust versions.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    data_dir().join("sessions").join(format!("{h:016x}.json"))
}

/// Progress summary for the home screen's recent list, without scanning.
pub fn peek_progress(root: &Path, recursive: bool) -> Option<(usize, usize)> {
    let r = Replay::load(root, recursive)?;
    let done = r.decisions.values().filter(|a| **a != Action::Skip).count();
    Some((done.min(r.total), r.total))
}

/// Forget all progress for a folder ("Start over").
pub fn delete_session(root: &Path, recursive: bool) {
    let f = session_file(root, recursive);
    let _ = std::fs::remove_file(f.with_extension("log"));
    let _ = std::fs::remove_file(f);
}

/// Atomic write: temp file then rename, so a crash never corrupts a session.
pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

// ---- app settings ----------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemePref {
    #[default]
    Dark,
    /// Neutral mid-grey, as in photo editors: judges brightness and colour without a black or white surround.
    Grey,
    Light,
    System,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Motion {
    #[default]
    Smooth,
    Snappy,
    Off,
}

impl Motion {
    pub fn scale(self) -> f32 {
        match self {
            Motion::Smooth => 1.0,
            Motion::Snappy => 0.55,
            Motion::Off => 0.0,
        }
    }
}

/// How far a drag must travel to count as a swipe.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SwipeDistance {
    Short,
    #[default]
    Medium,
    Long,
}

impl SwipeDistance {
    pub fn factor(self) -> f32 {
        match self {
            SwipeDistance::Short => 0.65,
            SwipeDistance::Medium => 1.0,
            SwipeDistance::Long => 1.4,
        }
    }
}

/// What happens to favorites (↑) on commit.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FavoritesMode {
    #[default]
    Copy,
    Move,
    KeepOnly,
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub recursive: bool,
    pub muted: bool,
    pub show_info: bool,
    pub show_pace: bool,
    pub theme: ThemePref,
    pub motion: Motion,
    pub swipe_distance: SwipeDistance,
    pub sort: SortOrder,
    pub autoplay: bool,
    pub loop_video: bool,
    pub favorites: FavoritesMode,
    /// Badge photos that look out of focus.
    pub flag_blurry: bool,
    /// Badge photos that have similar shots, with a side-by-side compare (G).
    pub show_similar: bool,
    pub recent: Vec<(String, bool)>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            recursive: false,
            muted: true,
            show_info: true,
            show_pace: true,
            theme: ThemePref::Dark,
            motion: Motion::Smooth,
            swipe_distance: SwipeDistance::Medium,
            sort: SortOrder::Name,
            autoplay: true,
            loop_video: true,
            favorites: FavoritesMode::Copy,
            flag_blurry: true,
            show_similar: true,
            recent: Vec::new(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read_to_string(data_dir().join("settings.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(t) = serde_json::to_string_pretty(self) {
            let _ = write_atomic(&data_dir().join("settings.json"), &t);
        }
    }

    pub fn push_recent(&mut self, root: &Path, recursive: bool) {
        let s = root.to_string_lossy().into_owned();
        self.recent.retain(|(p, r)| !(p.eq_ignore_ascii_case(&s) && *r == recursive));
        self.recent.insert(0, (s, recursive));
        self.recent.truncate(8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Kind;

    fn items(n: usize) -> Vec<Item> {
        (0..n)
            .map(|i| Item {
                rel: format!("{i}.jpg"),
                path: PathBuf::from(format!("{i}.jpg")),
                kind: Kind::Image,
                linked: vec![],
                size: 10,
                modified: None,
            })
            .collect()
    }

    #[test]
    fn decide_skip_undo() {
        let root = std::env::temp_dir().join("fotoswipe-nonexistent-root-xyz");
        let mut s = Session::new(root, false, items(3));
        s.decide(Action::Keep);
        s.decide(Action::Skip); // item 1 goes to the back
        assert_eq!(s.queue, [2, 1]);
        s.decide(Action::Delete);
        assert_eq!(s.stats().delete_bytes, 10);
        assert_eq!(s.undo(), Some((vec![2], Action::Delete)));
        assert_eq!(s.undo(), Some((vec![1], Action::Skip)));
        assert_eq!(s.queue, [1, 2]);
        assert!(s.decisions.get(&1).is_none());
        s.decide(Action::Favorite);
        assert_eq!(s.stats().favorite, 1);
    }

    #[test]
    fn batch_undo_and_filter() {
        let root = std::env::temp_dir().join("fotoswipe-nonexistent-root-batch");
        let mut s = Session::new(root, false, items(5));
        s.decide_many(&[(1, Action::Keep), (3, Action::Delete)]);
        assert_eq!(s.queue, [0, 2, 4]);
        s.set_filter(Some(vec![false, true, true, true, true]));
        assert_eq!(s.current(), Some(2));
        s.decide(Action::Keep);
        assert_eq!(s.queue, [0, 4]);
        s.undo();
        let (back, _) = s.undo().unwrap();
        assert_eq!(back, [1, 3]);
        assert_eq!(s.queue, [1, 3, 2, 0, 4]);
        assert!(s.decisions.is_empty());
    }

    #[test]
    fn journal_roundtrip() {
        let root = std::env::temp_dir().join(format!("fotoswipe-journal-test-{}", std::process::id()));
        let mut s = Session::new(root.clone(), false, items(4));
        s.decide(Action::Keep);
        s.take_journal().unwrap().write().unwrap();
        s.snapshot().write().unwrap();
        s.decide_many(&[(1, Action::Delete), (2, Action::Delete)]);
        s.decide(Action::Favorite);
        s.undo();
        s.take_journal().unwrap().write().unwrap();

        let r = Session::new(root.clone(), false, items(4));
        assert_eq!(r.decisions.len(), 3);
        assert_eq!(r.decisions.get(&2), Some(&Action::Delete));
        assert_eq!(r.queue, [3]);
        assert_eq!(peek_progress(&root, false), Some((3, 4)));
        let mut r = r;
        assert_eq!(r.undo().unwrap().0, [1, 2]);
        delete_session(&root, false);
        assert!(peek_progress(&root, false).is_none());
    }
}
