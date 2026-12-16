//! Applying decisions: copy favorites, then send rejected files to the Recycle Bin.
//! This is the only module that changes the user's files.

use std::path::{Path, PathBuf};

use crossbeam_channel::{Receiver, unbounded};
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE,
    FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName,
};
use windows::core::HSTRING;

use crate::media::FAVORITES_DIR;

pub struct Job {
    pub root: PathBuf,
    /// (item index, every file that belongs to it, size)
    pub delete: Vec<(usize, Vec<PathBuf>, u64)>,
    pub favorites: Vec<Vec<PathBuf>>,
    /// Move favorites into the folder instead of copying them.
    pub move_favorites: bool,
}

pub enum Progress {
    Step { done: usize, total: usize },
    Finished(Outcome),
}

pub struct Outcome {
    pub removed: Vec<usize>,
    /// Items still on disk afterwards (in use, access denied, ...).
    pub failed: Vec<usize>,
    pub freed: u64,
    /// Files copied or moved into the favorites folder.
    pub favorites_done: usize,
    pub favorites_failed: usize,
    pub favorites_moved: bool,
}

pub fn start(job: Job, ctx: egui::Context) -> Receiver<Progress> {
    let (tx, rx) = unbounded();
    std::thread::spawn(move || {
        crate::decode::com_init();

        let mut favorites_done = 0;
        if !job.favorites.is_empty() {
            let dest = job.root.join(FAVORITES_DIR);
            if std::fs::create_dir_all(&dest).is_ok() {
                for files in &job.favorites {
                    for f in files {
                        if let Some(name) = f.file_name() {
                            let target = unique_path(&dest, Path::new(name));
                            let ok = if job.move_favorites {
                                // Rename is instant on the same drive; copy+delete otherwise.
                                std::fs::rename(f, &target).is_ok()
                                    || (std::fs::copy(f, &target).is_ok() && std::fs::remove_file(f).is_ok())
                            } else {
                                std::fs::copy(f, &target).is_ok()
                            };
                            if ok {
                                favorites_done += 1;
                            }
                        }
                    }
                }
            }
        }

        let total = job.delete.len();
        let mut removed = Vec::new();
        let mut failed = Vec::new();
        let mut freed = 0;
        for (n, chunk) in job.delete.chunks(100).enumerate() {
            let paths: Vec<&PathBuf> = chunk.iter().flat_map(|(_, files, _)| files.iter()).collect();
            if let Err(e) = recycle(&paths) {
                eprintln!("recycle failed: {e}");
            }
            for (idx, files, size) in chunk {
                if !all_removed(files) {
                    failed.push(*idx);
                } else {
                    removed.push(*idx);
                    freed += size;
                }
            }
            let _ = tx.send(Progress::Step { done: ((n + 1) * 100).min(total), total });
            ctx.request_repaint();
        }
        let favorites_failed = job.favorites.iter().map(Vec::len).sum::<usize>() - favorites_done;
        let _ = tx.send(Progress::Finished(Outcome {
            removed, failed, freed, favorites_done, favorites_failed, favorites_moved: job.move_favorites,
        }));
        ctx.request_repaint();
    });
    rx
}

// A locked sidecar or an inaccessible path must keep the group available for retry.
fn all_removed(files: &[PathBuf]) -> bool {
    !files.is_empty() && files.iter().all(|path| matches!(path.try_exists(), Ok(false)))
}

#[test]
fn partial_group_is_not_counted_as_removed() {
    let existing = std::env::current_exe().unwrap();
    let missing = existing.with_extension("missing-test-sidecar");
    assert!(!all_removed(&[missing.clone(), existing]));
    assert!(all_removed(&[missing]));
    assert!(!all_removed(&[]));
}

/// One shell operation for many files: much faster than one per file, and undoable from the Recycle Bin.
fn recycle(paths: &[&PathBuf]) -> windows::core::Result<()> {
    unsafe {
        let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        // FOF_WANTNUKEWARNING: if a file can't be recycled (e.g. network drive), Windows asks
        // before deleting it permanently instead of doing it silently.
        op.SetOperationFlags(
            FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_NOERRORUI,
        )?;
        let mut any = false;
        for p in paths {
            if !p.exists() {
                continue;
            }
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(p.as_os_str()), None)?;
            op.DeleteItem(&item, None)?;
            any = true;
        }
        if any {
            op.PerformOperations()?;
        }
        Ok(())
    }
}

fn unique_path(dir: &Path, name: &Path) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = name.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = name.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

/// True when the folder is on a drive that may not have a Recycle Bin.
pub fn may_skip_recycle_bin(root: &Path) -> bool {
    let s = root.to_string_lossy();
    if s.starts_with(r"\\") {
        return true; // UNC network share
    }
    let drive: String = s.chars().take(3).collect(); // "D:\"
    const DRIVE_FIXED: u32 = 3;
    let t = unsafe { GetDriveTypeW(&HSTRING::from(drive)) };
    t != DRIVE_FIXED
}
