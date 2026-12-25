//! Work-unit planning (design §5).
//!
//! Inside a library call: fidelity. Between calls: control. The planner sizes
//! the gaps: candidates are grouped by top-level subtree; a subtree untouched
//! by rules and with no quiet-window stragglers becomes a directory unit (the
//! library walks it, preserving even parent-dir mtimes); everything else is
//! dispatched as explicit file batches.

use crate::catalog::CandidateFile;
use crate::protected::ProtectedPaths;
use crate::rules::EffectiveRules;
use crate::scanner::abs_path;
use crate::setapp::SymlinkTargets;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub const FILE_BATCH_SIZE: usize = 1000;
/// Directory units above this many known files are split into file batches so
/// pause/cancel latency stays bounded.
pub const DIR_UNIT_MAX_FILES: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkUnit {
    /// Fully-included subtree: pass the directory, let the library walk it.
    Dir(PathBuf),
    /// Explicit file list (partial selections, stragglers, single files).
    Files(Vec<PathBuf>),
}

impl WorkUnit {
    pub fn paths(&self) -> Vec<&Path> {
        match self {
            WorkUnit::Dir(path) => vec![path.as_path()],
            WorkUnit::Files(paths) => paths.iter().map(PathBuf::as_path).collect(),
        }
    }

    pub fn file_count_hint(&self) -> u64 {
        match self {
            WorkUnit::Dir(_) => 0,
            WorkUnit::Files(paths) => paths.len() as u64,
        }
    }

    /// Current logical bytes of the unit's files (fresh stat; for compressed
    /// files this is the decompressed footprint a migration must fit).
    pub fn logical_bytes_hint(&self) -> u64 {
        match self {
            WorkUnit::Dir(_) => 0,
            WorkUnit::Files(paths) => paths
                .iter()
                .filter_map(|p| p.symlink_metadata().ok())
                .map(|m| m.len())
                .sum(),
        }
    }
}

/// Plan using explicit file batches only — used by migration, which needs
/// exact per-unit control and byte accounting.
pub fn plan_file_batches(
    root_path: &Path,
    candidates: &[CandidateFile],
    rules: &EffectiveRules,
    quiet_cutoff_ns: i64,
) -> Plan {
    let mut plan = Plan::default();
    let eligible: Vec<&CandidateFile> = candidates
        .iter()
        .filter(|c| c.mtime_ns <= quiet_cutoff_ns && rules.is_included(&c.rel_path))
        .collect();
    plan.files_total = eligible.len() as u64;
    plan.bytes_total = eligible.iter().map(|c| c.size).sum();
    for chunk in eligible.chunks(FILE_BATCH_SIZE) {
        plan.units.push(WorkUnit::Files(
            chunk
                .iter()
                .map(|c| abs_path(root_path, &c.rel_path))
                .collect(),
        ));
    }
    plan
}

#[derive(Debug, Default)]
pub struct Plan {
    pub units: Vec<WorkUnit>,
    pub files_total: u64,
    pub bytes_total: u64,
}

/// `quiet_cutoff_ns`: files with mtime after this are left for the next sweep.
///
/// `protected` and `symlink_targets` shape dispatch, not candidacy (neither
/// ever becomes a candidate): a directory unit hands the whole subtree to the
/// library's own walker, so a subtree containing either must never be
/// dispatched as a directory.
///
/// `incompressible` counts the files per top-level directory already known not
/// to shrink. The walker would try them all again, so a directory where they
/// outnumber the real candidates is dispatched as file batches, giving up
/// folder-mtime preservation for it.
pub fn plan(
    root_path: &Path,
    candidates: &[CandidateFile],
    rules: &EffectiveRules,
    protected: &ProtectedPaths,
    symlink_targets: &SymlinkTargets,
    incompressible: &HashMap<String, u64>,
    quiet_cutoff_ns: i64,
) -> Plan {
    let mut plan = Plan::default();

    // Group by first path segment; "" (single-file root) and top-level files
    // group under "".
    let mut groups: BTreeMap<&str, Vec<&CandidateFile>> = BTreeMap::new();
    for candidate in candidates {
        let segment = candidate
            .rel_path
            .split_once('/')
            .map_or_else(|| top_level_key(&candidate.rel_path), |(first, _)| first);
        groups.entry(segment).or_default().push(candidate);
    }

    for (segment, group) in groups {
        let eligible: Vec<&CandidateFile> = group
            .iter()
            .copied()
            .filter(|c| c.mtime_ns <= quiet_cutoff_ns)
            .collect();
        if eligible.is_empty() {
            continue;
        }
        let has_stragglers = eligible.len() != group.len();

        plan.files_total += eligible.len() as u64;
        plan.bytes_total += eligible.iter().map(|c| c.size).sum::<u64>();

        let dir_unit_ok = !segment.is_empty()
            && group.iter().all(|c| c.rel_path.contains('/'))
            && !has_stragglers
            && !rules.touches_subtree(segment)
            && eligible.len() <= DIR_UNIT_MAX_FILES
            && incompressible.get(segment).copied().unwrap_or(0) <= eligible.len() as u64
            && protected.within(&root_path.join(segment)).is_empty()
            && !symlink_targets.any_within(&root_path.join(segment));

        if dir_unit_ok {
            plan.units.push(WorkUnit::Dir(root_path.join(segment)));
        } else {
            for chunk in eligible.chunks(FILE_BATCH_SIZE) {
                plan.units.push(WorkUnit::Files(
                    chunk
                        .iter()
                        .map(|c| abs_path(root_path, &c.rel_path))
                        .collect(),
                ));
            }
        }
    }
    plan
}

/// Top-level files (no '/') group under "" so they always go to file batches:
/// a Dir unit for the root itself would defeat checkpointing entirely.
fn top_level_key(_rel: &str) -> &'static str {
    ""
}

#[cfg(test)]
mod tests {
    use super::*;
    use cider_ipc::{MatchKind, Rule, RuleAction};

    fn candidate(rel: &str, size: u64, mtime_ns: i64) -> CandidateFile {
        CandidateFile {
            rel_path: rel.into(),
            size,
            mtime_ns,
        }
    }

    /// Protected set anchored at a home that matches nothing under /root.
    fn test_protected() -> ProtectedPaths {
        ProtectedPaths::from_home(Path::new("/nonexistent-home"))
    }

    #[test]
    fn mostly_incompressible_subtree_never_becomes_dir_unit() {
        let candidates = vec![
            candidate("docs/new.txt", 10, 100),
            candidate("photos/new.txt", 10, 100),
        ];
        let incompressible = HashMap::from([("docs".to_owned(), 1), ("photos".to_owned(), 500)]);
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &SymlinkTargets::default(),
            &incompressible,
            1000,
        );
        assert_eq!(
            plan.units,
            vec![
                WorkUnit::Dir(PathBuf::from("/root/docs")),
                WorkUnit::Files(vec![PathBuf::from("/root/photos/new.txt")]),
            ]
        );
    }

    #[test]
    fn protected_subtree_never_becomes_dir_unit() {
        // Home = /root, so /root/Library/... are protected paths. A clean
        // candidate group under Library must still dispatch as file batches:
        // a Dir unit would let the library's walker descend into Chrome.
        let protected = ProtectedPaths::from_home(Path::new("/root"));
        let candidates = vec![
            candidate("Library/Fonts/a.ttf", 10, 100),
            candidate("Library/Fonts/b.ttf", 20, 100),
        ];
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &protected,
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        assert_eq!(
            plan.units,
            vec![WorkUnit::Files(vec![
                PathBuf::from("/root/Library/Fonts/a.ttf"),
                PathBuf::from("/root/Library/Fonts/b.ttf"),
            ])],
            "Library group must not be a Dir unit while protected paths live under it"
        );
    }

    /// Incident 2026-09-25: the library's walker would compress a framework
    /// binary that SetappAgent later strips the compression flag from.
    #[test]
    fn subtree_with_symlink_targets_never_becomes_dir_unit() {
        let candidates = vec![
            candidate("Other.app/Contents/MacOS/Other", 30, 100),
            candidate("Setapp/Tool.app/Contents/Info.plist", 20, 100),
            candidate("Setapp/Tool.app/Contents/MacOS/Tool", 10, 100),
        ];
        let targets = SymlinkTargets::from([PathBuf::from(
            "/root/Setapp/Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Foo",
        )]);
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &targets,
            &HashMap::new(),
            1000,
        );
        assert_eq!(
            plan.units,
            vec![
                WorkUnit::Dir(PathBuf::from("/root/Other.app")),
                WorkUnit::Files(vec![
                    PathBuf::from("/root/Setapp/Tool.app/Contents/Info.plist"),
                    PathBuf::from("/root/Setapp/Tool.app/Contents/MacOS/Tool"),
                ]),
            ]
        );
    }

    #[test]
    fn clean_subtree_becomes_dir_unit() {
        let candidates = vec![
            candidate("proj/a.txt", 10, 100),
            candidate("proj/sub/b.txt", 20, 100),
            candidate("top.txt", 5, 100),
        ];
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        assert_eq!(plan.files_total, 3);
        assert_eq!(plan.bytes_total, 35);
        assert_eq!(
            plan.units,
            vec![
                WorkUnit::Files(vec![PathBuf::from("/root/top.txt")]),
                WorkUnit::Dir(PathBuf::from("/root/proj")),
            ]
        );
    }

    #[test]
    fn builtin_globs_make_directory_counts_irrelevant() {
        let root = Path::new("/root");
        let rules = crate::rules::effective_for(root, &[]);
        assert!(!rules.allows_directory_units());
        assert!(EffectiveRules::empty().allows_directory_units());

        let candidates = [candidate("docs/new.txt", 10, 100)];
        for counts in [HashMap::new(), HashMap::from([("docs".into(), 500)])] {
            let plan = plan(
                root,
                &candidates,
                &rules,
                &test_protected(),
                &SymlinkTargets::default(),
                &counts,
                1000,
            );
            assert_eq!(
                plan.units,
                vec![WorkUnit::Files(vec![root.join("docs/new.txt")])]
            );
        }
    }

    #[test]
    fn rules_force_file_batches() {
        let rules = EffectiveRules::new(&[Rule {
            pattern: "proj/skip.txt".into(),
            match_kind: MatchKind::Path,
            action: RuleAction::Exclude,
        }])
        .unwrap();
        let candidates = vec![
            candidate("proj/a.txt", 10, 100),
            candidate("proj/b.txt", 20, 100),
        ];
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &rules,
            &test_protected(),
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        assert_eq!(
            plan.units,
            vec![WorkUnit::Files(vec![
                PathBuf::from("/root/proj/a.txt"),
                PathBuf::from("/root/proj/b.txt"),
            ])]
        );
    }

    #[test]
    fn quiet_window_excludes_recent_files_and_downgrades_to_batches() {
        let candidates = vec![
            candidate("proj/old.txt", 10, 100),
            candidate("proj/hot.txt", 20, 5000),
        ];
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        // hot.txt is inside the quiet window: skip it, and don't dispatch the
        // dir (the library would sweep hot.txt in).
        assert_eq!(plan.files_total, 1);
        assert_eq!(
            plan.units,
            vec![WorkUnit::Files(vec![PathBuf::from("/root/proj/old.txt")])]
        );
    }

    #[test]
    fn all_quiet_yields_empty_plan() {
        let candidates = vec![candidate("proj/hot.txt", 20, 5000)];
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        assert!(plan.units.is_empty());
        assert_eq!(plan.files_total, 0);
    }

    #[test]
    fn large_groups_chunk_into_batches() {
        let candidates: Vec<CandidateFile> = (0..2500)
            .map(|i| candidate(&format!("f{i:04}.txt"), 1, 100))
            .collect();
        let plan = plan(
            Path::new("/root"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        assert_eq!(plan.units.len(), 3); // 1000 + 1000 + 500
        assert_eq!(plan.files_total, 2500);
    }

    #[test]
    fn single_file_root_plans_directly() {
        let candidates = vec![candidate("", 100, 50)];
        let plan = plan(
            Path::new("/root/file.txt"),
            &candidates,
            &EffectiveRules::empty(),
            &test_protected(),
            &SymlinkTargets::default(),
            &HashMap::new(),
            1000,
        );
        assert_eq!(
            plan.units,
            vec![WorkUnit::Files(vec![PathBuf::from("/root/file.txt")])]
        );
    }
}
