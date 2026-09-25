//! Hard safety boundary (incident 2026-08-10): paths that must never be
//! compressed, regardless of user configuration.
//!
//! Applesauce replaces files by renaming a compressed copy over the original.
//! For a live database (Chrome's LevelDB registries, Mail, Messages, …) the
//! owning process keeps writing through its open descriptor to the unlinked
//! original inode, leaving the on-path snapshot transactionally inconsistent
//! even though byte verification passed. These paths are therefore excluded
//! by a layer *separate* from user rules: nothing in the rules engine can
//! re-include them, and the executor re-checks immediately before handing
//! paths to the library so stale catalog state cannot bypass it.

use std::path::{Path, PathBuf};

/// Home-relative live application stores.
const HOME_PROTECTED: &[&str] = &[
    // Apple Cider must never touch its own live catalog/WAL/socket state.
    "Library/Application Support/AppleCider",
    // Browsers: profile directories are multi-file transactional stores
    // (LevelDB, SQLite) that are open for the browser's entire lifetime.
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Google/Chrome Beta",
    "Library/Application Support/Google/Chrome Canary",
    "Library/Application Support/Google/Chrome for Testing",
    "Library/Application Support/Chromium",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Vivaldi",
    "Library/Application Support/Arc",
    "Library/Application Support/Firefox",
    "Library/Application Support/Thunderbird",
    "Library/Application Support/Opera Software",
    // macOS live stores.
    "Library/Mail",
    "Library/Messages",
    "Library/Safari",
    "Library/Cookies",
    "Library/Calendars",
    "Library/Reminders",
    "Library/Accounts",
    "Library/WebKit",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Suggestions",
    // Already covered by built-in rules; repeated here so the guarantee is
    // non-overridable and enforced at the executor too.
    "Library/Mobile Documents",
    "Library/CloudStorage",
    "Library/Keychains",
    "Library/Biome",
];

/// The reason string recorded in the catalog and shown in the UI.
pub const PROTECTED_REASON: &str = "protected: live application data";

/// Version of the safety policy, recorded in every audit row so future
/// incident analysis can tell which rules were in force at the time.
/// Bump when `HOME_PROTECTED`, the db-marker patterns, or enforcement
/// boundaries change.
///
/// 2: Setapp symlink targets are never compressed (`setapp`).
pub const POLICY_VERSION: u32 = 2;

#[derive(Debug, Clone)]
pub struct ProtectedPaths {
    /// (lowercased normalized form for matching, original path for display)
    entries: Vec<(String, PathBuf)>,
}

fn normalized(path: &Path) -> String {
    // macOS system volumes are case-insensitive by default; compare
    // lowercased, trailing-slash-trimmed forms.
    let s = path.to_string_lossy().to_lowercase();
    s.trim_end_matches('/').to_owned()
}

impl ProtectedPaths {
    pub fn from_home(home: &Path) -> Self {
        let entries = HOME_PROTECTED
            .iter()
            .map(|rel| {
                let abs = home.join(rel);
                // Resolve symlinks where the path exists so a symlinked root
                // can't dodge the comparison; fall back to the literal path.
                let resolved = abs.canonicalize().unwrap_or(abs);
                (normalized(&resolved), resolved)
            })
            .collect();
        Self { entries }
    }

    /// Built from `$HOME`. Fails closed: with no home directory there is no
    /// user data to protect paths *under*, but callers treat construction
    /// failure as "protect everything" at the root_add boundary.
    pub fn current() -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        Some(Self::from_home(Path::new(&home)))
    }

    /// Is `path` equal to or inside any protected path?
    pub fn is_protected(&self, path: &Path) -> bool {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let candidate = normalized(&resolved);
        self.entries.iter().any(|(prefix, _)| {
            candidate == *prefix || candidate.starts_with(&format!("{prefix}/"))
        })
    }

    /// Protected paths that live inside `root` (for excluding during scans
    /// and for decontaminating stale catalog rows).
    pub fn within(&self, root: &Path) -> Vec<PathBuf> {
        let root_norm = normalized(root);
        let root_prefix = format!("{root_norm}/");
        self.entries
            .iter()
            .filter(|(prefix, _)| prefix.starts_with(&root_prefix) || *prefix == root_norm)
            .map(|(_, original)| original.clone())
            .collect()
    }

    /// Split paths into (allowed, protected). The executor's final gate.
    pub fn partition<'a>(&self, paths: Vec<&'a Path>) -> (Vec<&'a Path>, Vec<&'a Path>) {
        paths.into_iter().partition(|p| !self.is_protected(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> ProtectedPaths {
        ProtectedPaths::from_home(Path::new("/Users/test"))
    }

    #[test]
    fn equal_and_descendant_paths_are_protected() {
        let protected = fixture();
        let chrome = Path::new("/Users/test/Library/Application Support/Google/Chrome");
        assert!(protected.is_protected(chrome));
        assert!(protected.is_protected(&chrome.join("Default")));
        assert!(protected.is_protected(&chrome.join("Default/Sync Data/LevelDB/MANIFEST-000001")));
        // Own catalog directory.
        assert!(protected.is_protected(Path::new(
            "/Users/test/Library/Application Support/AppleCider/catalog.db"
        )));
    }

    #[test]
    fn case_variants_are_protected() {
        let protected = fixture();
        assert!(protected.is_protected(Path::new(
            "/users/test/library/application support/google/chrome/default"
        )));
        assert!(protected.is_protected(Path::new(
            "/Users/test/LIBRARY/Application Support/Google/CHROME"
        )));
    }

    #[test]
    fn unrelated_paths_are_not_protected() {
        let protected = fixture();
        assert!(!protected.is_protected(Path::new("/Users/test/Documents/report.txt")));
        assert!(!protected.is_protected(Path::new(
            "/Users/test/Library/Application Support/Sublime Text"
        )));
        // Name prefix must respect path boundaries.
        assert!(!protected.is_protected(Path::new(
            "/Users/test/Library/Application Support/Google/Chrome Extras Backup"
        )));
        // Another user's Chrome dir is that user's problem.
        assert!(!protected.is_protected(Path::new(
            "/Users/other/Library/Application Support/Google/Chrome"
        )));
    }

    #[test]
    fn within_finds_protected_paths_under_root() {
        let protected = fixture();
        let under_home = protected.within(Path::new("/Users/test"));
        assert!(under_home
            .iter()
            .any(|p| p.ends_with("Google/Chrome")));
        let under_library = protected.within(Path::new("/Users/test/Library"));
        assert!(under_library.iter().any(|p| p.ends_with("Messages")));
        assert!(protected.within(Path::new("/Users/test/Documents")).is_empty());
    }

    #[test]
    fn partition_gates_paths() {
        let protected = fixture();
        let chrome = PathBuf::from(
            "/Users/test/Library/Application Support/Google/Chrome/Default/History",
        );
        let doc = PathBuf::from("/Users/test/Documents/a.txt");
        let (kept, dropped) =
            protected.partition(vec![chrome.as_path(), doc.as_path()]);
        assert_eq!(kept, vec![doc.as_path()]);
        assert_eq!(dropped, vec![chrome.as_path()]);
    }
}
