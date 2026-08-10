//! FSEvents-backed change tracking (design §4 tier 2): each managed root is
//! watched recursively; changed paths mark their parent directory dirty.
//! Sweeps then rescan only dirty subtrees, and `Continuous` schedules fire
//! after a quiet debounce instead of on a clock.

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Above this many distinct dirty dirs, collapse to "rescan the whole root" —
/// a full walk beats tracking overhead at that point.
const DIRTY_DIR_CAP: usize = 10_000;

#[derive(Default)]
struct DirtyState {
    dirs: HashSet<PathBuf>,
    last_change: Option<Instant>,
    /// A full scan completed while watching: incremental scans are sound.
    baseline: bool,
}

#[derive(Default)]
struct Tracker {
    roots: Mutex<Vec<(i64, PathBuf)>>,
    state: Mutex<HashMap<i64, DirtyState>>,
}

impl Tracker {
    fn note(&self, changed: &Path) {
        let roots = self.roots.lock().unwrap();
        for (root_id, root_path) in roots.iter() {
            if !changed.starts_with(root_path) {
                continue;
            }
            // The parent covers both file changes and dir create/delete.
            let dirty_dir = if changed == root_path {
                root_path.clone()
            } else {
                changed
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| root_path.clone())
            };
            let mut state = self.state.lock().unwrap();
            let entry = state.entry(*root_id).or_default();
            if entry.dirs.len() >= DIRTY_DIR_CAP {
                entry.dirs.clear();
                entry.dirs.insert(root_path.clone());
            } else {
                entry.dirs.insert(dirty_dir.clone());
            }
            entry.last_change = Some(Instant::now());
        }
    }
}

pub struct RootWatcher {
    tracker: Arc<Tracker>,
    watcher: Mutex<RecommendedWatcher>,
}

impl RootWatcher {
    pub fn new() -> notify::Result<Self> {
        let tracker = Arc::new(Tracker::default());
        let handler_tracker = Arc::clone(&tracker);
        let watcher = notify::recommended_watcher(
            move |result: notify::Result<notify::Event>| {
                if let Ok(event) = result {
                    for path in &event.paths {
                        handler_tracker.note(path);
                    }
                }
            },
        )?;
        Ok(Self {
            tracker,
            watcher: Mutex::new(watcher),
        })
    }

    pub fn watch_root(&self, root_id: i64, path: &Path) {
        if let Err(e) = self
            .watcher
            .lock()
            .unwrap()
            .watch(path, RecursiveMode::Recursive)
        {
            tracing::warn!("cannot watch {}: {e}", path.display());
            return;
        }
        self.tracker
            .roots
            .lock()
            .unwrap()
            .push((root_id, path.to_path_buf()));
    }

    pub fn unwatch_root(&self, root_id: i64) {
        let mut roots = self.tracker.roots.lock().unwrap();
        if let Some(pos) = roots.iter().position(|(id, _)| *id == root_id) {
            let (_, path) = roots.remove(pos);
            let _ = self.watcher.lock().unwrap().unwatch(&path);
        }
        self.tracker.state.lock().unwrap().remove(&root_id);
    }

    /// Record that a full scan finished while watching; from now on the dirty
    /// set alone is enough to keep the catalog current.
    pub fn mark_baseline(&self, root_id: i64) {
        let mut state = self.tracker.state.lock().unwrap();
        state.entry(root_id).or_default().baseline = true;
    }

    /// Dirty dirs for a sweep, deduplicated (no dir with a dirty ancestor),
    /// clearing the set. `None` means "no baseline yet — do a full scan";
    /// `Some(empty)` means the catalog is already current.
    pub fn take_dirty(&self, root_id: i64) -> Option<Vec<PathBuf>> {
        let mut state = self.tracker.state.lock().unwrap();
        let entry = state.entry(root_id).or_default();
        if !entry.baseline {
            return None;
        }
        let mut dirs: Vec<PathBuf> = entry.dirs.drain().collect();
        entry.last_change = None;
        dirs.sort();
        let mut deduped: Vec<PathBuf> = Vec::with_capacity(dirs.len());
        for dir in dirs {
            match deduped.last() {
                Some(kept) if dir.starts_with(kept) => {}
                _ => deduped.push(dir),
            }
        }
        Some(deduped)
    }

    /// (dirty dir count, time since last change) — the continuous scheduler's
    /// inputs.
    pub fn dirty_info(&self, root_id: i64) -> (usize, Option<Duration>) {
        let state = self.tracker.state.lock().unwrap();
        match state.get(&root_id) {
            Some(entry) => (entry.dirs.len(), entry.last_change.map(|t| t.elapsed())),
            None => (0, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn dedupes_nested_dirty_dirs() {
        let watcher = RootWatcher::new().unwrap();
        let root = PathBuf::from("/tmp/w");
        watcher.tracker.roots.lock().unwrap().push((1, root.clone()));
        watcher.mark_baseline(1);
        watcher.tracker.note(&root.join("a/b/file.txt"));
        watcher.tracker.note(&root.join("a/b/c/file2.txt"));
        watcher.tracker.note(&root.join("z/file3.txt"));
        let dirty = watcher.take_dirty(1).unwrap();
        assert_eq!(dirty, vec![root.join("a/b"), root.join("z")]);
        // Cleared after take.
        assert_eq!(watcher.take_dirty(1).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn no_baseline_means_full_scan() {
        let watcher = RootWatcher::new().unwrap();
        watcher.tracker.roots.lock().unwrap().push((1, "/tmp/w".into()));
        watcher.tracker.note(Path::new("/tmp/w/x"));
        assert!(watcher.take_dirty(1).is_none());
    }

    /// Live FSEvents: writes under a watched dir surface as dirty parents.
    #[test]
    fn live_events_mark_dirty() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        // FSEvents reports canonical paths; /tmp is a symlink to /private/tmp.
        let root = dir.path().canonicalize().unwrap();
        let watcher = RootWatcher::new().unwrap();
        watcher.watch_root(7, &root);
        watcher.mark_baseline(7);

        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/new.txt"), b"data").unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (count, _) = watcher.dirty_info(7);
            if count > 0 {
                break;
            }
            assert!(Instant::now() < deadline, "no FSEvents within 10s");
            std::thread::sleep(Duration::from_millis(100));
        }
        let dirty = watcher.take_dirty(7).unwrap();
        assert!(
            dirty.iter().any(|d| d.starts_with(&root)),
            "dirty dirs {dirty:?} under {root:?}"
        );
    }
}
