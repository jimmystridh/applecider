//! Incident 2026-09-25: compressed files whose UF_COMPRESSED flag another
//! process cleared while the decmpfs payload stayed in place. The kernel then
//! serves the empty data fork, so the file reads as 0 bytes; for a framework
//! binary, dyld aborts the app at launch with "Library not loaded … ()".
//!
//! Setting the flag again is the exact inverse of the damage: the kernel
//! re-validates the decmpfs header and the original bytes come back.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

pub const ORPHANED_REASON: &str =
    "compression flag cleared by another app (data intact, repaired on next sweep)";

/// A regular file that reads as empty while an intact-looking decmpfs header
/// says it holds data. Only empty files pay the xattr read.
pub fn is_orphaned(path: &Path, metadata: &Metadata) -> bool {
    metadata.is_file()
        && metadata.len() == 0
        && metadata.st_flags() & libc::UF_COMPRESSED == 0
        && payload_size(path).is_some_and(|size| size > 0)
}

/// Uncompressed size recorded in the file's decmpfs header.
fn payload_size(path: &Path) -> Option<u64> {
    let info = applesauce::info::get(path).ok()?;
    info.decmpfs_info?
        .ok()
        .map(|decmpfs| decmpfs.orig_file_size)
}

/// Set UF_COMPRESSED again and prove every original byte reads back.
/// On a failed read-back the flags are put back as they were. Returns the
/// restored logical size.
pub fn restore(path: &Path) -> io::Result<u64> {
    // O_NOFOLLOW + fchflags: following a symlink is how the damage happened.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !is_orphaned(path, &metadata) {
        return Err(io::Error::other("not an orphaned compressed file"));
    }
    let expected = payload_size(path).unwrap_or(0);
    let original_flags = metadata.st_flags();
    set_flags(&file, original_flags | libc::UF_COMPRESSED)?;
    match read_back_len(path) {
        Ok(read) if read == expected => Ok(expected),
        outcome => {
            let _ = set_flags(&file, original_flags);
            Err(match outcome {
                Ok(read) => io::Error::other(format!(
                    "restored file reads {read} bytes, decmpfs header says {expected}"
                )),
                Err(e) => e,
            })
        }
    }
}

fn set_flags(file: &File, flags: u32) -> io::Result<()> {
    // SAFETY: the fd is open for the duration of the call.
    if unsafe { libc::fchflags(file.as_raw_fd(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn read_back_len(path: &Path) -> io::Result<u64> {
    io::copy(&mut File::open(path)?, &mut io::sink())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use applesauce::progress::{Progress, Task};
    use std::fs;

    struct Quiet;

    impl Progress for Quiet {
        type Task = Quiet;
        fn error(&self, path: &Path, message: &str) {
            panic!("{}: {message}", path.display());
        }
        fn file_task(&self, _path: &Path, _size: u64) -> Quiet {
            Quiet
        }
    }

    impl Task for Quiet {
        fn increment(&self, _amt: u64) {}
        fn error(&self, message: &str) {
            panic!("{message}");
        }
    }

    /// Compress `path` in place through the library, like a sweep would.
    pub(crate) fn compress(path: &Path) {
        let mut compressor = applesauce::FileCompressor::new();
        compressor.recursive_compress(
            [path],
            applesauce::compressor::Kind::Lzfse,
            1.0,
            5,
            &Quiet,
            true,
        );
        let flags = path.symlink_metadata().unwrap().st_flags();
        assert_ne!(flags & libc::UF_COMPRESSED, 0, "fixture must be compressed");
    }

    /// What SetappAgent's attribute pass does to a symlink target: the BSD
    /// flags are reset, the decmpfs xattrs stay behind.
    pub(crate) fn strip_compressed_flag(path: &Path) {
        let file = File::open(path).unwrap();
        let flags = file.metadata().unwrap().st_flags();
        set_flags(&file, flags & !libc::UF_COMPRESSED).unwrap();
    }

    #[test]
    fn stripped_flag_is_detected_and_restored_losslessly() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("Foo");
        let content: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        fs::write(&path, &content).unwrap();
        compress(&path);
        assert!(!is_orphaned(&path, &path.symlink_metadata().unwrap()));

        strip_compressed_flag(&path);
        let metadata = path.symlink_metadata().unwrap();
        assert_eq!(metadata.len(), 0, "damaged file reads as empty");
        assert!(is_orphaned(&path, &metadata));

        assert_eq!(restore(&path).unwrap(), content.len() as u64);
        let metadata = path.symlink_metadata().unwrap();
        assert_ne!(metadata.st_flags() & libc::UF_COMPRESSED, 0);
        assert_eq!(fs::read(&path).unwrap(), content);
    }

    #[test]
    fn plain_empty_files_are_not_orphaned() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("empty");
        fs::write(&path, b"").unwrap();
        assert!(!is_orphaned(&path, &path.symlink_metadata().unwrap()));
        assert!(restore(&path).is_err());
    }

    #[test]
    fn restore_refuses_to_follow_symlinks() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let target = dir.path().join("Foo");
        fs::write(&target, vec![b'f'; 100_000]).unwrap();
        compress(&target);
        strip_compressed_flag(&target);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(restore(&link).is_err());
        assert!(is_orphaned(&target, &target.symlink_metadata().unwrap()));
    }
}
