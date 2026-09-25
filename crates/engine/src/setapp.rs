//! Incident 2026-09-25: SetappAgent re-applies recorded attributes to every
//! item of the app bundles it manages, symlinks included, through
//! `FileManager.setAttributes` — which follows symlinks. Each symlink's
//! attributes land on its target: FinderInfo becomes `slnk`/`rhap` and the
//! BSD flags are reset, clearing UF_COMPRESSED (see `orphans`). Framework
//! binaries are exactly such targets (`Foo.framework/Foo ->
//! Versions/Current/Foo`), so every compressed Setapp app died at launch on
//! the agent's next pass.
//!
//! Files reachable through a symlink inside a Setapp folder are therefore
//! never compressed, and already-compressed ones are decompressed. Symlink
//! targets elsewhere stay eligible: no other location showed the damage.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const SYMLINK_TARGET_REASON: &str =
    "symlink target in a Setapp app (SetappAgent would clear its compression flag)";

/// Folders Setapp installs its apps into.
#[derive(Debug, Clone)]
pub struct SetappFolders {
    dirs: Vec<PathBuf>,
}

impl SetappFolders {
    pub fn at(dirs: Vec<PathBuf>) -> Self {
        let dirs = dirs
            .into_iter()
            .map(|dir| dir.canonicalize().unwrap_or(dir))
            .collect();
        Self { dirs }
    }

    pub fn current() -> Self {
        let mut dirs = vec![PathBuf::from("/Applications/Setapp")];
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(Path::new(&home).join("Applications/Setapp"));
        }
        Self::at(dirs)
    }

    /// Regular files inside `root` that a symlink in a Setapp app points at.
    /// Whole app bundles are walked: a bundle's symlinks may sit outside
    /// `root` and still point into it.
    pub fn symlink_targets(&self, root: &Path) -> SymlinkTargets {
        let mut targets = BTreeSet::new();
        for scope in self.dirs.iter().filter_map(|dir| walk_scope(dir, root)) {
            let walker = jwalk::WalkDir::new(&scope).skip_hidden(false);
            for entry in walker.into_iter().flatten() {
                if !entry.file_type().is_symlink() {
                    continue;
                }
                let Ok(target) = entry.path().canonicalize() else {
                    continue; // dangling
                };
                if target.starts_with(root) && target.symlink_metadata().is_ok_and(|m| m.is_file())
                {
                    targets.insert(target);
                }
            }
        }
        SymlinkTargets(targets)
    }
}

fn walk_scope(setapp_dir: &Path, root: &Path) -> Option<PathBuf> {
    if setapp_dir.starts_with(root) {
        return Some(setapp_dir.to_path_buf());
    }
    let app = root.strip_prefix(setapp_dir).ok()?.components().next();
    Some(app.map_or_else(|| setapp_dir.to_path_buf(), |app| setapp_dir.join(app)))
}

/// Canonical paths of files that must never stay compressed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SymlinkTargets(BTreeSet<PathBuf>);

impl SymlinkTargets {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.0.contains(path)
    }

    pub fn any_within(&self, dir: &Path) -> bool {
        self.0.iter().any(|target| target.starts_with(dir))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Path> {
        self.0.iter().map(PathBuf::as_path)
    }
}

impl<const N: usize> From<[PathBuf; N]> for SymlinkTargets {
    fn from(paths: [PathBuf; N]) -> Self {
        Self(paths.into())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// `<setapp>/Tool.app` with one versioned framework, laid out like the
    /// real ones: `Foo.framework/{Foo,Resources} -> Versions/Current/…`.
    pub(crate) fn setapp_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let setapp = dir.path().canonicalize().unwrap().join("Setapp");
        let framework = setapp.join("Tool.app/Contents/Frameworks/Foo.framework");
        fs::create_dir_all(framework.join("Versions/A/Resources")).unwrap();
        fs::create_dir_all(setapp.join("Tool.app/Contents/MacOS")).unwrap();
        fs::write(framework.join("Versions/A/Foo"), vec![b'f'; 64 * 1024]).unwrap();
        fs::write(
            framework.join("Versions/A/Resources/Info.plist"),
            vec![b'p'; 8192],
        )
        .unwrap();
        fs::write(
            setapp.join("Tool.app/Contents/MacOS/Tool"),
            vec![b't'; 64 * 1024],
        )
        .unwrap();
        symlink("A", framework.join("Versions/Current")).unwrap();
        symlink("Versions/Current/Foo", framework.join("Foo")).unwrap();
        symlink("Versions/Current/Resources", framework.join("Resources")).unwrap();
        (dir, setapp)
    }

    fn framework_binary(setapp: &Path) -> PathBuf {
        setapp.join("Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Foo")
    }

    #[test]
    fn framework_binaries_are_symlink_targets() {
        let (_dir, setapp) = setapp_fixture();
        let folders = SetappFolders::at(vec![setapp.clone()]);
        let parent = setapp.parent().unwrap();

        // Directory targets (Resources, Versions/Current) are not included:
        // resetting a directory's flags loses nothing.
        let expected = SymlinkTargets::from([framework_binary(&setapp)]);
        assert_eq!(
            folders.symlink_targets(parent),
            expected,
            "root above Setapp"
        );
        assert_eq!(
            folders.symlink_targets(&setapp),
            expected,
            "root = Setapp folder"
        );
        let frameworks = setapp.join("Tool.app/Contents/Frameworks");
        assert_eq!(
            folders.symlink_targets(&frameworks),
            expected,
            "root inside a bundle"
        );
        // Root = the target's own directory: the symlink sits outside it,
        // two levels up in the same bundle, and must still be found.
        let versions_a = frameworks.join("Foo.framework/Versions/A");
        assert_eq!(folders.symlink_targets(&versions_a), expected);
    }

    #[test]
    fn symlinks_outside_setapp_do_not_count() {
        let (dir, setapp) = setapp_fixture();
        let elsewhere = dir.path().canonicalize().unwrap().join("Other.app");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("lib.1.dylib"), vec![b'l'; 8192]).unwrap();
        symlink("lib.1.dylib", elsewhere.join("lib.dylib")).unwrap();

        let targets = SetappFolders::at(vec![setapp.clone()]).symlink_targets(dir.path());
        assert!(!targets.contains(&elsewhere.join("lib.1.dylib")));
        assert!(targets.contains(&framework_binary(&setapp)));
        assert!(SetappFolders::at(vec![setapp])
            .symlink_targets(&elsewhere)
            .is_empty());
    }

    #[test]
    fn any_within_respects_component_boundaries() {
        let targets = SymlinkTargets::from([PathBuf::from("/A/Setapp/Tool.app/Foo")]);
        assert!(targets.any_within(Path::new("/A/Setapp")));
        assert!(targets.any_within(Path::new("/A")));
        assert!(!targets.any_within(Path::new("/A/Set")));
        assert!(!targets.any_within(Path::new("/A/Setapp/Tool.app/Foo/x")));
    }
}
