//! Selection-rule resolution per design §4.
//!
//! Semantics:
//! - The root is implicitly included.
//! - Path rules (from tri-state checkboxes) resolve nearest-ancestor-wins.
//! - Glob rules are exclude-only and apply after path rules — except that an
//!   explicit include rule *on the path itself* overrides globs, so a user can
//!   re-include one file a preset would exclude.

use cider_ipc::{MatchKind, Rule, RuleAction};
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug)]
pub struct EffectiveRules {
    path_rules: HashMap<String, RuleAction>,
    globs: GlobSet,
    has_globs: bool,
}

impl EffectiveRules {
    pub fn new(rules: &[Rule]) -> Result<Self, globset::Error> {
        let mut path_rules = HashMap::new();
        let mut builder = GlobSetBuilder::new();
        let mut has_globs = false;
        for rule in rules {
            match rule.match_kind {
                MatchKind::Path => {
                    path_rules.insert(normalize(&rule.pattern), rule.action);
                }
                MatchKind::Glob => {
                    // Glob rules are exclude-only by design; include globs are ignored.
                    if rule.action == RuleAction::Exclude {
                        builder.add(Glob::new(&rule.pattern)?);
                        has_globs = true;
                    }
                }
            }
        }
        Ok(Self {
            path_rules,
            globs: builder.build()?,
            has_globs,
        })
    }

    pub fn empty() -> Self {
        Self::new(&[]).expect("empty rule set builds")
    }

    pub fn is_empty(&self) -> bool {
        self.path_rules.is_empty() && !self.has_globs
    }

    /// Nearest path rule on `rel_path` or an ancestor, with its distance
    /// (0 = on the path itself).
    fn nearest_path_rule(&self, rel_path: &str) -> Option<(RuleAction, usize)> {
        if self.path_rules.is_empty() {
            return None;
        }
        let mut current = rel_path;
        let mut distance = 0;
        loop {
            if let Some(action) = self.path_rules.get(current) {
                return Some((*action, distance));
            }
            match current.rfind('/') {
                Some(idx) => current = &current[..idx],
                None => return None,
            }
            distance += 1;
        }
    }

    /// Should the file at `rel_path` be part of the effective set?
    pub fn is_included(&self, rel_path: &str) -> bool {
        let rel_path = normalize(rel_path);
        match self.nearest_path_rule(&rel_path) {
            Some((RuleAction::Exclude, _)) => false,
            Some((RuleAction::Include, 0)) => true, // explicit self-include beats globs
            _ => !self.globs.is_match(&rel_path),
        }
    }

    /// Can the whole directory at `rel_path` be skipped during a walk?
    /// Conservative: only when nothing under it can be included.
    pub fn prune_dir(&self, rel_path: &str) -> bool {
        let rel_path = normalize(rel_path);
        let excluded_here = match self.nearest_path_rule(&rel_path) {
            Some((RuleAction::Exclude, _)) => true,
            Some((RuleAction::Include, _)) => false,
            // A directory-shaped glob (e.g. **/node_modules/**) matches any
            // probe child; extension globs like *.mp4 won't, and correctly so.
            None => self.globs.is_match(format!("{rel_path}/\u{0}probe")),
        };
        if !excluded_here {
            return false;
        }
        // An include rule strictly inside this directory blocks pruning.
        let prefix = format!("{rel_path}/");
        !self.path_rules.iter().any(|(pattern, action)| {
            *action == RuleAction::Include && pattern.starts_with(&prefix)
        })
    }

    /// Globs require explicit file batches in every subtree.
    pub(crate) fn allows_directory_units(&self) -> bool {
        !self.has_globs
    }

    /// True when any rule could affect paths under `rel_prefix` — used by the
    /// planner to decide whether a subtree can be dispatched as a whole
    /// directory unit.
    pub fn touches_subtree(&self, rel_prefix: &str) -> bool {
        if !self.allows_directory_units() {
            return true;
        }
        let rel_prefix = normalize(rel_prefix);
        if self.nearest_path_rule(&rel_prefix).is_some() {
            return true;
        }
        let prefix = format!("{rel_prefix}/");
        self.path_rules.keys().any(|p| p.starts_with(&prefix))
    }
}

fn normalize(path: &str) -> String {
    path.trim_matches('/').to_owned()
}

/// Cloud-sync roots that must never be swept: rewriting materialized files
/// (even byte-identical, mtime-preserved) makes sync engines re-hash and
/// potentially re-upload everything; File Provider mounts also serve
/// dataless placeholders that compression would force-download.
const CLOUD_SYNC_ROOTS: &[&str] = &[
    "Library/Mobile Documents", // iCloud Drive
    "Library/CloudStorage",     // Google Drive, Dropbox, OneDrive, … (File Provider)
];

/// Home-relative directories excluded from every sweep.
const HOME_EXCLUDED: &[&str] = &[
    "Library/Mobile Documents",
    "Library/CloudStorage",
    "Library/Keychains",
    "Library/Biome",
    "Library/Application Support/Google/Chrome",
];

/// Legacy/Maestral Dropbox sync roots sit at the top of the home directory as
/// `Dropbox` or `Dropbox (<account>)` — the modern File Provider client is
/// already covered by Library/CloudStorage.
fn is_dropbox_dir_name(name: &str) -> bool {
    name == "Dropbox" || name.starts_with("Dropbox (")
}

/// Directory patterns excluded anywhere in any root.
const ANYWHERE_EXCLUDED: &[&str] = &[".Trash", ".Trashes", "*.photoslibrary", "*.musiclibrary"];

/// Is `path` inside a cloud-sync root under `home`? Used to reject adding
/// such paths as managed locations outright.
pub fn inside_cloud_sync_root(home: &Path, path: &Path) -> bool {
    if CLOUD_SYNC_ROOTS
        .iter()
        .any(|rel| path.starts_with(home.join(rel)))
    {
        return true;
    }
    if let Ok(rel) = path.strip_prefix(home) {
        if let Some(first) = rel.components().next() {
            return is_dropbox_dir_name(&first.as_os_str().to_string_lossy());
        }
    }
    false
}

/// Rules the engine always applies, regardless of user configuration
/// (design §9 policy). Not stored in the catalog, so they can't be deleted.
pub fn builtin_rules(root_path: &Path) -> Vec<Rule> {
    match std::env::var_os("HOME") {
        Some(home) => builtin_rules_with_home(root_path, Path::new(&home)),
        None => builtin_rules_with_home(root_path, Path::new("/nonexistent")),
    }
}

fn builtin_rules_with_home(root_path: &Path, home: &Path) -> Vec<Rule> {
    let mut rules: Vec<Rule> = Vec::new();
    for pattern in ANYWHERE_EXCLUDED {
        // Both spellings: globset's `**/x` does not match a root-level `x`.
        for glob in [format!("{pattern}/**"), format!("**/{pattern}/**")] {
            rules.push(Rule {
                pattern: glob,
                match_kind: MatchKind::Glob,
                action: RuleAction::Exclude,
            });
        }
    }

    let mut push_path_exclude = |abs: &Path| {
        if let Ok(rel) = abs.strip_prefix(root_path) {
            if !rel.as_os_str().is_empty() {
                rules.push(Rule {
                    pattern: rel.to_string_lossy().into_owned(),
                    match_kind: MatchKind::Path,
                    action: RuleAction::Exclude,
                });
            }
        }
    };
    for special in HOME_EXCLUDED {
        push_path_exclude(&home.join(special));
    }
    // Dropbox-style sync roots are discovered by name at the top of home.
    if let Ok(entries) = std::fs::read_dir(home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if is_dropbox_dir_name(&name.to_string_lossy()) {
                push_path_exclude(&home.join(&name));
            }
        }
    }
    rules
}

/// The rule set actually enforced for a root: stored user rules plus the
/// built-in safety exclusions.
pub fn effective_for(root_path: &Path, stored: &[Rule]) -> EffectiveRules {
    let mut merged = stored.to_vec();
    merged.extend(builtin_rules(root_path));
    EffectiveRules::new(&merged).unwrap_or_else(|_| {
        // Stored rules are validated on write; builtins are static. If this
        // ever fails, fall back to builtins alone rather than sweeping wide.
        EffectiveRules::new(&builtin_rules(root_path)).expect("builtin rules build")
    })
}

/// Shipped exclusion presets (design §4).
pub fn preset_rules(preset: &str) -> Vec<Rule> {
    let glob = |pattern: &str| Rule {
        pattern: pattern.to_owned(),
        match_kind: MatchKind::Glob,
        action: RuleAction::Exclude,
    };
    match preset {
        "media" => [
            "*.mp4", "*.m4v", "*.mov", "*.heic", "*.jpg", "*.jpeg", "*.png", "*.gif", "*.zip",
            "*.gz", "*.xz", "*.zst", "*.bz2", "*.7z", "*.dmg", "*.aar", "*.jar",
        ]
        .iter()
        .map(|p| glob(p))
        .collect(),
        "developer" => ["**/node_modules/**", "**/target/**", "**/.git/objects/**"]
            .iter()
            .map(|p| glob(p))
            .collect(),
        "vm" => ["*.sparsebundle", "*.sparseimage", "*.vmdk", "*.qcow2", "*.vdi"]
            .iter()
            .map(|p| glob(p))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path_rule(pattern: &str, action: RuleAction) -> Rule {
        Rule {
            pattern: pattern.to_owned(),
            match_kind: MatchKind::Path,
            action,
        }
    }

    fn exclude_glob(pattern: &str) -> Rule {
        Rule {
            pattern: pattern.to_owned(),
            match_kind: MatchKind::Glob,
            action: RuleAction::Exclude,
        }
    }

    #[test]
    fn root_implicitly_included() {
        let rules = EffectiveRules::empty();
        assert!(rules.is_included("a/b/c.txt"));
        assert!(!rules.prune_dir("a"));
        assert!(rules.is_empty());
    }

    #[test]
    fn nearest_ancestor_wins() {
        let rules = EffectiveRules::new(&[
            path_rule("a", RuleAction::Exclude),
            path_rule("a/b", RuleAction::Include),
        ])
        .unwrap();
        assert!(!rules.is_included("a/x.txt"));
        assert!(rules.is_included("a/b/y.txt"));
        assert!(!rules.is_included("a/c/z.txt"));
        // 'a' itself can't be pruned: an include lives beneath it.
        assert!(!rules.prune_dir("a"));
        assert!(rules.prune_dir("a/c"));
    }

    #[test]
    fn globs_exclude_but_self_include_overrides() {
        let rules = EffectiveRules::new(&[
            exclude_glob("*.mp4"),
            path_rule("keep/this.mp4", RuleAction::Include),
        ])
        .unwrap();
        assert!(!rules.is_included("movie.mp4"));
        assert!(rules.is_included("notes.txt"));
        assert!(rules.is_included("keep/this.mp4"));
    }

    #[test]
    fn directory_glob_prunes_but_extension_glob_does_not() {
        let rules = EffectiveRules::new(&[exclude_glob("**/node_modules/**"), exclude_glob("*.mp4")])
            .unwrap();
        assert!(rules.prune_dir("proj/node_modules"));
        assert!(!rules.prune_dir("proj/src"));
        assert!(!rules.is_included("proj/node_modules/x/y.js"));
        assert!(rules.is_included("proj/src/main.rs"));
    }

    #[test]
    fn touches_subtree_detects_rules_below() {
        let rules = EffectiveRules::new(&[path_rule("a/b/c", RuleAction::Exclude)]).unwrap();
        assert!(rules.touches_subtree("a"));
        assert!(rules.touches_subtree("a/b/c"));
        assert!(!rules.touches_subtree("z"));

        let with_globs = EffectiveRules::new(&[exclude_glob("*.mp4")]).unwrap();
        assert!(with_globs.touches_subtree("anything"));
    }

    #[test]
    fn builtin_rules_exclude_cloud_and_trash() {
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let rules = builtin_rules(&home);
        let effective = EffectiveRules::new(&rules).unwrap();

        // iCloud Drive and File Provider mounts are excluded and pruned.
        assert!(!effective.is_included("Library/Mobile Documents/com~apple~CloudDocs/doc.txt"));
        assert!(effective.prune_dir("Library/CloudStorage"));
        assert!(effective.prune_dir("Library/Mobile Documents"));
        assert!(!effective.is_included("Library/CloudStorage/GoogleDrive-x/file.txt"));

        // Applesauce replaces files atomically. Replacing a live Chrome
        // LevelDB file leaves Chrome writing to the unlinked original inode
        // and can make the web-app registry unrecoverable on restart.
        assert!(effective.prune_dir("Library/Application Support/Google/Chrome"));
        assert!(!effective.is_included(
            "Library/Application Support/Google/Chrome/Default/Sync Data/LevelDB/MANIFEST-000001"
        ));

        // Trash and media libraries are excluded anywhere, including root level.
        assert!(effective.prune_dir(".Trash"));
        assert!(effective.prune_dir("Documents/.Trash"));
        assert!(effective.prune_dir("Pictures/Photos Library.photoslibrary"));
        assert!(!effective.is_included("Pictures/Photos Library.photoslibrary/originals/x.heic"));

        // Ordinary content is untouched.
        assert!(effective.is_included("Documents/report.txt"));
        assert!(effective.is_included("Library/Application Support/App/data.json"));
    }

    #[test]
    fn builtin_rules_scoped_to_root() {
        // A root elsewhere gets the anywhere-globs but no home-relative paths.
        let rules = builtin_rules(Path::new("/Volumes/X/data"));
        let effective = EffectiveRules::new(&rules).unwrap();
        assert!(effective.prune_dir(".Trashes"));
        assert!(effective.is_included("Library/CloudStorage/whatever.txt"));
    }

    #[test]
    fn cloud_sync_root_detection() {
        let home = Path::new("/Users/x");
        assert!(inside_cloud_sync_root(
            home,
            Path::new("/Users/x/Library/CloudStorage/GoogleDrive-a/b")
        ));
        assert!(inside_cloud_sync_root(
            home,
            Path::new("/Users/x/Library/Mobile Documents")
        ));
        assert!(!inside_cloud_sync_root(home, Path::new("/Users/x/Library")));
        assert!(!inside_cloud_sync_root(home, Path::new("/Users/x/Documents")));

        // Dropbox at the top of home, in all its naming variants.
        assert!(inside_cloud_sync_root(home, Path::new("/Users/x/Dropbox")));
        assert!(inside_cloud_sync_root(
            home,
            Path::new("/Users/x/Dropbox (Maestral)/docs")
        ));
        assert!(inside_cloud_sync_root(
            home,
            Path::new("/Users/x/Dropbox (Acme Inc)/x/y")
        ));
        // A folder that merely starts with the word is not a sync root.
        assert!(!inside_cloud_sync_root(
            home,
            Path::new("/Users/x/Dropbox-archive")
        ));
        // Dropbox elsewhere on disk is not a home sync root.
        assert!(!inside_cloud_sync_root(
            home,
            Path::new("/Volumes/X/Dropbox")
        ));
    }

    #[test]
    fn builtin_rules_exclude_dropbox_dirs() {
        // Fake home with a Maestral-style Dropbox folder.
        let home = tempfile::tempdir_in("/private/tmp").unwrap();
        std::fs::create_dir(home.path().join("Dropbox (Test)")).unwrap();
        std::fs::create_dir(home.path().join("Dropbox-archive")).unwrap();

        let rules = builtin_rules_with_home(home.path(), home.path());
        let effective = EffectiveRules::new(&rules).unwrap();
        assert!(!effective.is_included("Dropbox (Test)/report.txt"));
        assert!(effective.prune_dir("Dropbox (Test)"));
        assert!(effective.is_included("Dropbox-archive/report.txt"));
        assert!(effective.is_included("Documents/report.txt"));
    }

    #[test]
    fn effective_for_merges_user_and_builtin() {
        let user = vec![path_rule("skipme", RuleAction::Exclude)];
        let effective = effective_for(Path::new("/Volumes/X"), &user);
        assert!(!effective.is_included("skipme/a.txt"));
        assert!(effective.prune_dir(".Trash"));
        assert!(effective.is_included("normal/a.txt"));
    }

    #[test]
    fn presets_build() {
        for preset in ["media", "developer", "vm"] {
            let rules = preset_rules(preset);
            assert!(!rules.is_empty());
            EffectiveRules::new(&rules).unwrap();
        }
    }
}
