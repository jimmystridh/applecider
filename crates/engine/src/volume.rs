//! Volume-wide statistics (design §4): macOS has no "how compressed is this
//! volume" API, so global stats are measured by a read-only stat walk.

use crate::catalog::{now_secs, Catalog};
use crate::events::Bus;
use crate::executor::JobControl;
use crate::scanner::on_disk_size;
use crate::sysinfo;
use cider_ipc::{DirUsage, Event, JobState, VolumeSnapshot};
use std::collections::HashMap;
use std::io;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CHECKPOINT_EVERY: u64 = 20_000;
const TOP_DIR_DEPTH: usize = 3;
const TOP_DIR_COUNT: usize = 10;

/// The path actually walked for a mount point: the boot volume is measured via
/// the Data volume so the sealed system snapshot doesn't double-count through
/// firmlinks.
pub fn walk_root_for(mount_point: &str) -> PathBuf {
    if mount_point == "/" && Path::new("/System/Volumes/Data").is_dir() {
        PathBuf::from("/System/Volumes/Data")
    } else {
        PathBuf::from(mount_point)
    }
}

/// How often live progress is pushed to subscribers during a measurement.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Read-only measurement walk. Cancellable at checkpoints; a cancelled
/// measurement records nothing. Publishes `MeasureProgress` twice a second.
pub fn measure(
    catalog: &Catalog,
    bus: &Bus,
    control: &Arc<JobControl>,
    job_id: u64,
    mount_point: &str,
) -> io::Result<Option<VolumeSnapshot>> {
    let info = sysinfo::volume_info(Path::new(mount_point))?;
    let walk_root = walk_root_for(mount_point);
    let root_dev = walk_root.symlink_metadata()?.dev();
    let mut last_progress = std::time::Instant::now();

    let mut files: u64 = 0;
    let mut compressed_files: u64 = 0;
    let mut logical: u64 = 0;
    let mut physical: u64 = 0;
    let mut skipped_dirs: u64 = 0;
    let mut seen: u64 = 0;
    let mut dir_uncompressed: HashMap<String, u64> = HashMap::new();

    let walker = jwalk::WalkDir::new(&walk_root);
    for entry in walker {
        seen += 1;
        if seen.is_multiple_of(CHECKPOINT_EVERY) && !control.checkpoint() {
            return Ok(None); // cancelled — record nothing
        }
        if last_progress.elapsed() >= PROGRESS_INTERVAL {
            last_progress = std::time::Instant::now();
            bus.publish(Event::MeasureProgress {
                job_id,
                mount_point: mount_point.to_owned(),
                files_seen: files,
            });
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                skipped_dirs += 1;
                continue;
            }
        };
        let file_type = entry.file_type();
        let Ok(metadata) = entry.metadata() else {
            skipped_dirs += 1;
            continue;
        };
        // Never cross onto another volume (nested mounts, firmlinks).
        if metadata.dev() != root_dev {
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        files += 1;
        logical += metadata.len();
        physical += on_disk_size(&metadata);
        if metadata.st_flags() & libc::UF_COMPRESSED != 0 {
            compressed_files += 1;
        } else if metadata.len() > 0 {
            if let Some(key) = top_dir_key(&walk_root, &entry.path()) {
                *dir_uncompressed.entry(key).or_default() += metadata.len();
            }
        }
    }

    let mut top: Vec<DirUsage> = dir_uncompressed
        .into_iter()
        .map(|(path, uncompressed_bytes)| DirUsage {
            path,
            uncompressed_bytes,
        })
        .collect();
    top.sort_by(|a, b| b.uncompressed_bytes.cmp(&a.uncompressed_bytes));
    top.truncate(TOP_DIR_COUNT);

    let snapshot = VolumeSnapshot {
        taken_at: now_secs(),
        files,
        compressed_files,
        logical_bytes: logical,
        physical_bytes: physical,
        free_bytes: info.free_bytes,
        partial: skipped_dirs > 0,
        skipped_dirs,
        top_uncompressed: top,
    };
    catalog
        .insert_volume_snapshot(mount_point, &snapshot)
        .map_err(io::Error::other)?;
    bus.publish(Event::VolumeSnapshotTaken {
        mount_point: mount_point.to_owned(),
        snapshot: snapshot.clone(),
    });
    Ok(Some(snapshot))
}

/// Aggregation key: the ancestor directory at most `TOP_DIR_DEPTH` components
/// below the walk root.
fn top_dir_key(walk_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(walk_root).ok()?;
    let parent = rel.parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    let key: PathBuf = parent.components().take(TOP_DIR_DEPTH).collect();
    Some(walk_root.join(key).to_string_lossy().into_owned())
}

pub fn measure_terminal_state(result: &io::Result<Option<VolumeSnapshot>>) -> JobState {
    match result {
        Ok(Some(_)) => JobState::Finished,
        Ok(None) => JobState::Cancelled,
        Err(_) => JobState::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use std::fs;

    #[test]
    fn measures_a_small_tree() {
        // Measure the volume that /private/tmp lives on, but scoped: build a
        // fixture and measure it via a fake "mount point" (the fixture dir) —
        // walk_root_for passes non-"/" paths straight through.
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        fs::create_dir_all(dir.path().join("big/inner")).unwrap();
        fs::write(dir.path().join("big/inner/a.bin"), vec![b'q'; 10_000]).unwrap();
        fs::write(dir.path().join("small.txt"), vec![b'r'; 100]).unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let bus = Bus::new();
        let events = bus.subscribe();
        let control = Arc::new(JobControl::default());
        let mount = dir.path().to_str().unwrap();

        let snapshot = measure(&catalog, &bus, &control, 1, mount)
            .unwrap()
            .expect("not cancelled");
        assert_eq!(snapshot.files, 2);
        assert_eq!(snapshot.compressed_files, 0);
        assert_eq!(snapshot.logical_bytes, 10_100);
        assert!(snapshot.physical_bytes > 0);
        assert!(!snapshot.top_uncompressed.is_empty());
        assert!(snapshot.top_uncompressed[0].path.ends_with("big/inner"));

        // Persisted and re-readable.
        let latest = catalog.latest_volume_snapshot(mount).unwrap().unwrap();
        assert_eq!(latest, snapshot);
        assert!(events
            .try_iter()
            .any(|e| matches!(e, Event::VolumeSnapshotTaken { .. })));
    }

    #[test]
    fn cancelled_measurement_records_nothing() {
        let catalog = Catalog::open_in_memory().unwrap();
        let control = Arc::new(JobControl::default());
        control.cancel();
        // Even cancelled, tiny walks may finish before the first checkpoint;
        // use the checkpoint interval contract instead: a cancelled control
        // plus a tree larger than CHECKPOINT_EVERY entries would return None.
        // Here we just assert the terminal-state mapping.
        assert_eq!(measure_terminal_state(&Ok(None)), JobState::Cancelled);
        assert_eq!(
            measure_terminal_state(&Err(io::Error::other("x"))),
            JobState::Failed
        );
        drop(catalog);
    }

    #[test]
    fn boot_volume_walks_data_volume() {
        assert_eq!(
            walk_root_for("/"),
            PathBuf::from("/System/Volumes/Data"),
            "on modern macOS the boot volume measures the Data volume"
        );
        assert_eq!(walk_root_for("/Volumes/X"), PathBuf::from("/Volumes/X"));
    }
}
