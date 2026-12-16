//! Live folder watching: notices files added, removed or renamed outside FotoSwipe while a
//! folder is open. Events are debounced; the app then re-scans in the background and merges.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
use notify::{EventKind, RecursiveMode, Watcher as _};

use crate::media::{self, FAVORITES_DIR};

/// Quiet time after the last change before re-scanning (copies arrive in bursts).
const SETTLE: Duration = Duration::from_millis(1200);

pub struct Watcher {
    _inner: notify::RecommendedWatcher,
    rx: Receiver<Instant>,
    ctx: egui::Context,
    /// Time of the latest change not yet acted on.
    pending_since: Option<Instant>,
}

impl Watcher {
    pub fn start(root: &Path, recursive: bool, ctx: egui::Context) -> Option<Watcher> {
        let (tx, rx) = unbounded();
        let root_buf: PathBuf = root.to_path_buf();
        let ctx2 = ctx.clone();
        let mut inner = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if matches!(ev.kind, EventKind::Access(_)) {
                return;
            }
            if ev.paths.iter().any(|p| relevant(&root_buf, p)) {
                let _ = tx.send(Instant::now());
                ctx2.request_repaint();
            }
        })
        .ok()?;
        let mode = if recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        inner.watch(root, mode).ok()?;
        Some(Watcher { _inner: inner, rx, ctx, pending_since: None })
    }

    /// True once changes have settled and a re-scan is due.
    pub fn poll(&mut self) -> bool {
        if let Some(t) = self.rx.try_iter().last() {
            self.pending_since = Some(t);
        }
        match self.pending_since {
            Some(t) if t.elapsed() >= SETTLE => {
                self.pending_since = None;
                true
            }
            Some(t) => {
                // Wake up again when the quiet period is over, even if nothing else repaints.
                self.ctx.request_repaint_after(SETTLE.saturating_sub(t.elapsed()) + Duration::from_millis(20));
                false
            }
            None => false,
        }
    }
}

/// Media files and folders count; our own favorites folder and temp files don't.
fn relevant(root: &Path, p: &Path) -> bool {
    if let Ok(rel) = p.strip_prefix(root) {
        if rel.components().any(|c| c.as_os_str() == FAVORITES_DIR) {
            return false;
        }
    }
    let ext = media::ext_of(p);
    ext.is_empty() || media::is_wanted(p)
}
