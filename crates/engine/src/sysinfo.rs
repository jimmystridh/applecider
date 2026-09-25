//! Thin wrappers over the syscalls the engine needs: `statfs` for volume
//! identity/capacity/fs-type, and a power-source probe for the scheduler gates.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `SF_DATALESSFAULT` from `sys/stat.h`: the file's content lives elsewhere
/// (iCloud placeholder); reading it would trigger a download.
pub const SF_DATALESS: u32 = 0x4000_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub fs_type: String,
    pub mount_point: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
}

impl VolumeInfo {
    /// decmpfs transparent compression works on APFS and HFS+ only.
    pub fn supports_compression(&self) -> bool {
        matches!(self.fs_type.as_str(), "apfs" | "hfs")
    }

    pub fn free_fraction(&self) -> f64 {
        if self.capacity_bytes == 0 {
            return 0.0;
        }
        self.free_bytes as f64 / self.capacity_bytes as f64
    }
}

pub fn volume_info(path: &Path) -> io::Result<VolumeInfo> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    let mut buf = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: c_path is valid and null-terminated; buf is sized for statfs.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statfs returned success, so buf is initialized.
    let stat = unsafe { buf.assume_init() };

    // SAFETY: statfs guarantees these are null-terminated C strings.
    let fs_type = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: as above.
    let mount_point = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }
        .to_string_lossy()
        .into_owned();

    let block = u64::from(stat.f_bsize);
    Ok(VolumeInfo {
        fs_type,
        mount_point,
        capacity_bytes: stat.f_blocks * block,
        free_bytes: stat.f_bavail * block,
    })
}

/// All user-relevant mounted volumes: the boot volume plus anything under
/// /Volumes. System service mounts (devfs, Preboot, VM, …) are filtered out.
pub fn list_volumes() -> Vec<VolumeInfo> {
    let mut mounts: *mut libc::statfs = std::ptr::null_mut();
    // SAFETY: getmntinfo allocates and owns the returned array; with
    // MNT_NOWAIT it returns cached statfs data.
    let count = unsafe { libc::getmntinfo(&mut mounts, libc::MNT_NOWAIT) };
    if count <= 0 || mounts.is_null() {
        return Vec::new();
    }
    // SAFETY: getmntinfo returned `count` initialized entries.
    let stats = unsafe { std::slice::from_raw_parts(mounts, count as usize) };

    stats
        .iter()
        .filter_map(|stat| {
            // SAFETY: statfs strings are null-terminated.
            let fs_type = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: as above.
            let mount_point = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }
                .to_string_lossy()
                .into_owned();

            if matches!(fs_type.as_str(), "devfs" | "autofs" | "nullfs" | "lifs") {
                return None;
            }
            if mount_point.starts_with("/System/Volumes")
                || mount_point.starts_with("/private/var")
                || mount_point.starts_with("/dev")
            {
                return None;
            }
            let block = u64::from(stat.f_bsize);
            Some(VolumeInfo {
                fs_type,
                mount_point,
                capacity_bytes: stat.f_blocks * block,
                free_bytes: stat.f_bavail * block,
            })
        })
        .collect()
}

/// True when running on AC power (or when the answer can't be determined —
/// desktops without a battery report no battery source at all).
pub fn on_ac_power() -> bool {
    match Command::new("/usr/bin/pmset").args(["-g", "batt"]).output() {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            !text.contains("'Battery Power'")
        }
        Err(_) => true,
    }
}

/// True when the CPU isn't being thermally throttled (design §6 gate).
/// Reads `pmset -g therm`'s CPU_Speed_Limit; missing data counts as OK.
pub fn thermal_ok() -> bool {
    match Command::new("/usr/bin/pmset").args(["-g", "therm"]).output() {
        Ok(output) => parse_thermal_ok(&String::from_utf8_lossy(&output.stdout)),
        Err(_) => true,
    }
}

fn parse_thermal_ok(text: &str) -> bool {
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            if key.contains("CPU_Speed_Limit") {
                if let Ok(limit) = value.trim().parse::<u32>() {
                    return limit >= 80;
                }
            }
        }
    }
    true
}

/// True when macOS Low Power Mode is enabled.
pub fn low_power_mode() -> bool {
    match Command::new("/usr/bin/pmset").args(["-g"]).output() {
        Ok(output) => parse_low_power_mode(&String::from_utf8_lossy(&output.stdout)),
        Err(_) => false,
    }
}

fn parse_low_power_mode(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line.starts_with("lowpowermode") && line.ends_with('1')
    })
}

// ---------------------------------------------------------------------------
// Open-file snapshot (audit support)
// ---------------------------------------------------------------------------

/// `struct vnode_fdinfowithpath` from sys/proc_info.h: 24-byte proc_fileinfo,
/// 152-byte vnode_info, then the path. Only the path is read, so the leading
/// fields stay as opaque bytes (total size 1200, matching
/// PROC_PIDFDVNODEPATHINFO).
#[repr(C)]
struct VnodeFdInfoWithPath {
    _proc_fileinfo: [u8; 24],
    _vnode_info: [u8; 152],
    vip_path: [libc::c_char; libc::PATH_MAX as usize],
}

impl Default for VnodeFdInfoWithPath {
    fn default() -> Self {
        Self {
            _proc_fileinfo: [0; 24],
            _vnode_info: [0; 152],
            vip_path: [0; libc::PATH_MAX as usize],
        }
    }
}

impl libproc::libproc::file_info::PIDFDInfo for VnodeFdInfoWithPath {
    fn flavor() -> libproc::libproc::file_info::PIDFDInfoFlavor {
        libproc::libproc::file_info::PIDFDInfoFlavor::VNodePathInfo
    }
}

/// Best-effort snapshot of every file path currently held open by processes
/// this user can inspect. Used by the audit trail's "open at preflight"
/// signal — a *hint*, never a safety decision (design: database safety is
/// transaction-scoped, not file-scoped). Returns None when process listing
/// fails entirely.
pub fn open_file_paths() -> Option<HashSet<PathBuf>> {
    use libproc::libproc::file_info::{pidfdinfo, ListFDs, ProcFDType};
    use libproc::libproc::proc_pid::listpidinfo;
    use libproc::processes::{pids_by_type, ProcFilter};

    let pids = pids_by_type(ProcFilter::All).ok()?;
    let mut open = HashSet::new();
    for pid in pids {
        if pid == 0 {
            continue;
        }
        let pid = pid as i32;
        // Processes we can't inspect (other users, entitled system daemons)
        // are silently skipped; their files can't be ours to compress anyway.
        let Ok(fds) = listpidinfo::<ListFDs>(pid, 4096) else {
            continue;
        };
        for fd in fds {
            if fd.proc_fdtype != ProcFDType::VNode as u32 {
                continue;
            }
            let Ok(info) = pidfdinfo::<VnodeFdInfoWithPath>(pid, fd.proc_fd) else {
                continue;
            };
            // SAFETY: the kernel null-terminates vip_path.
            let path = unsafe { CStr::from_ptr(info.vip_path.as_ptr()) };
            let bytes = path.to_bytes();
            if !bytes.is_empty() {
                open.insert(PathBuf::from(
                    std::ffi::OsStr::from_bytes(bytes).to_os_string(),
                ));
            }
        }
    }
    Some(open)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statfs_on_tmp() {
        let info = volume_info(Path::new("/private/tmp")).unwrap();
        assert!(info.capacity_bytes > 0);
        assert!(!info.mount_point.is_empty());
        assert_eq!(info.fs_type, "apfs");
        assert!(info.supports_compression());
    }

    #[test]
    fn power_probe_does_not_panic() {
        let _ = on_ac_power();
    }

    #[test]
    fn thermal_parsing() {
        assert!(parse_thermal_ok("CPU_Speed_Limit \t= 100\nCPU_Available_CPUs = 10"));
        assert!(!parse_thermal_ok("CPU_Speed_Limit = 50"));
        assert!(parse_thermal_ok("Note: No thermal warning level has been recorded"));
        assert!(parse_thermal_ok(""));
    }

    #[test]
    fn low_power_mode_parsing() {
        assert!(parse_low_power_mode(" lowpowermode        1"));
        assert!(!parse_low_power_mode(" lowpowermode        0"));
        assert!(!parse_low_power_mode("System-wide power settings:"));
    }

    #[test]
    fn live_probes_do_not_panic() {
        let _ = thermal_ok();
        let _ = low_power_mode();
    }

    /// The snapshot must see files our own process holds open.
    #[test]
    fn open_file_snapshot_sees_own_files() {
        let file = tempfile::NamedTempFile::new_in("/private/tmp").unwrap();
        let path = file.path().canonicalize().unwrap();
        let snapshot = open_file_paths().expect("snapshot available");
        assert!(
            snapshot.contains(&path),
            "snapshot ({} entries) misses our own open file {}",
            snapshot.len(),
            path.display()
        );
    }

    #[test]
    fn volume_list_includes_boot_volume() {
        let volumes = list_volumes();
        assert!(volumes.iter().any(|v| v.mount_point == "/"));
        assert!(volumes
            .iter()
            .all(|v| !v.mount_point.starts_with("/System/Volumes")));
    }
}
