//! Drive enumeration.
//!
//! Each drive is queried on its own short-lived thread. A disconnected network share can
//! block `GetVolumeInformationW` or `GetDiskFreeSpaceExW` for a long time, so every drive
//! gets a deadline of [`QUERY_TIMEOUT`]; a drive that misses it is reported with
//! `available == false` and its query thread is left to finish (or hang) on its own.

use std::path::PathBuf;
use std::time::Duration;

/// Linux: mount table, sysfs and `statvfs` (see `drives_linux.rs`). Shared with `files` and
/// `watch`.
#[cfg(target_os = "linux")]
#[path = "drives_linux.rs"]
pub(crate) mod linux;

/// Per-drive deadline for all of its queries.
pub const QUERY_TIMEOUT: Duration = Duration::from_millis(1500);

/// Drive type as reported by `GetDriveTypeW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriveKind {
    Unknown,
    /// Path exists but no root directory is mounted (e.g. an empty card reader slot).
    NoRootDir,
    Removable,
    Fixed,
    Network,
    CdRom,
    RamDisk,
}

/// Information about one logical drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    /// Drive root, e.g. `C:\`.
    pub root: PathBuf,
    pub kind: DriveKind,
    /// Volume label; empty if none or unavailable.
    pub label: String,
    /// File system name such as `NTFS`, `exFAT`; empty if unavailable.
    pub fs_name: String,
    pub serial: Option<u32>,
    pub total_bytes: Option<u64>,
    /// Bytes available to the current user.
    pub free_bytes: Option<u64>,
    /// False if the drive timed out or was not ready. Such drives still appear in the list
    /// so the UI can show them as unavailable.
    pub available: bool,
    /// Underlying block device or network source (e.g. `/dev/sdb1`, `//nas/share`), when known.
    pub device: Option<String>,
    /// GVFS mount URI (e.g. `smb://nas/photos/`, `sftp://host/`, `mtp://...`), when mounted via GVFS.
    pub mount_uri: Option<String>,
    /// True when the mount can be unmounted from the sidebar.
    pub can_unmount: bool,
    /// True when the drive supports safe eject / power-off (removable USB / optical drives).
    pub can_eject: bool,
    /// False when a removable device/partition is plugged in but not mounted yet (click to mount).
    pub mounted: bool,
}

/// Result of safely unmounting or ejecting a drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmountOutcome {
    /// The filesystem or GVFS share was unmounted.
    Unmounted,
    /// The filesystem was unmounted and the removable device was powered off / ejected.
    Ejected,
}

/// One process currently holding a drive mount open (working directory, open file, or mmap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountBlocker {
    pub pid: u32,
    /// Executable / process name (e.g. `bash`, `vlc`, `antigravity`).
    pub name: String,
    /// Up to a few sample open paths or working directories inside the mount.
    pub paths: Vec<String>,
    /// True when this process is the current ZXraw Explorer process itself.
    pub is_self: bool,
}

/// Outcome of asking blocking processes to close before retrying an unmount.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseBlockersReport {
    /// PIDs that exited cleanly (or were already gone).
    pub closed: Vec<u32>,
    /// PIDs still alive after waiting.
    pub still_running: Vec<u32>,
    /// PIDs refused (e.g. self/init) or not owned by the current user (`EPERM`).
    pub skipped: Vec<u32>,
}

/// Returns true when an unmount error message indicates the drive is busy / in use.
pub fn is_unmount_busy_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("drive is in use")
        || lower.contains("target is busy")
        || lower.contains("device or resource busy")
        || lower.contains("is busy")
        || lower.contains("in use")
}

/// Mounts a present-but-unmounted removable block device (`/dev/sdb1`) or GVFS activation URI
/// (`mtp://...`, `gphoto2://...`) on Linux and returns its mounted local path.
#[cfg(target_os = "linux")]
pub fn mount_drive(
    device: Option<&str>,
    activation_uri: Option<&str>,
) -> crate::Result<PathBuf> {
    linux::mount_drive(device, activation_uri)
}

#[cfg(not(target_os = "linux"))]
pub fn mount_drive(
    _device: Option<&str>,
    _activation_uri: Option<&str>,
) -> crate::Result<PathBuf> {
    Err(crate::WinError::Unsupported)
}

/// Safely unmounts (and when `eject` is true, powers off / ejects) a drive or GVFS mount.
///
/// Runs external tools directly via argument vectors (never a shell) with bounded timeouts.
#[cfg(target_os = "linux")]
pub fn unmount_drive(
    root: &std::path::Path,
    mount_uri: Option<&str>,
    device: Option<&str>,
    eject: bool,
) -> crate::Result<UnmountOutcome> {
    linux::unmount_drive(root, mount_uri, device, eject, false)
}

#[cfg(not(target_os = "linux"))]
pub fn unmount_drive(
    _root: &std::path::Path,
    _mount_uri: Option<&str>,
    _device: Option<&str>,
    _eject: bool,
) -> crate::Result<UnmountOutcome> {
    Err(crate::WinError::Unsupported)
}

/// Unmounts (and optionally powers off) a drive or GVFS mount, with optional `force`
/// (lazy/force unmount for busy mounts).
#[cfg(target_os = "linux")]
pub fn unmount_drive_with_options(
    root: &std::path::Path,
    mount_uri: Option<&str>,
    device: Option<&str>,
    eject: bool,
    force: bool,
) -> crate::Result<UnmountOutcome> {
    linux::unmount_drive(root, mount_uri, device, eject, force)
}

#[cfg(not(target_os = "linux"))]
pub fn unmount_drive_with_options(
    _root: &std::path::Path,
    _mount_uri: Option<&str>,
    _device: Option<&str>,
    _eject: bool,
    _force: bool,
) -> crate::Result<UnmountOutcome> {
    Err(crate::WinError::Unsupported)
}

/// Lists user-inspectable processes currently holding open files, working directories, or
/// memory-mapped files under `root`.
#[cfg(target_os = "linux")]
pub fn find_mount_blockers(root: &std::path::Path) -> Vec<MountBlocker> {
    linux::find_mount_blockers(root)
}

#[cfg(not(target_os = "linux"))]
pub fn find_mount_blockers(_root: &std::path::Path) -> Vec<MountBlocker> {
    Vec::new()
}

/// Requests the given blocking processes to exit (`SIGTERM`, and optionally `SIGKILL` if
/// `force_kill` is true and they ignore `SIGTERM`). Never signals init (`pid <= 1`) or the
/// current process.
#[cfg(target_os = "linux")]
pub fn close_mount_blockers(pids: &[u32], force_kill: bool) -> CloseBlockersReport {
    linux::close_mount_blockers(pids, force_kill)
}

#[cfg(not(target_os = "linux"))]
pub fn close_mount_blockers(_pids: &[u32], _force_kill: bool) -> CloseBlockersReport {
    CloseBlockersReport::default()
}

/// Lists logical drives with their type, label, file system, serial and space.
///
/// Never blocks longer than roughly [`QUERY_TIMEOUT`] per drive, all drives in parallel.
/// On Linux the drives are the user-visible mounts of `/proc/self/mountinfo` (the root, the
/// home mount, and `/media`, `/mnt`, `/run/media` file systems); `available` is false for a
/// mount whose space query did not finish in time. Empty on other targets.
#[cfg(windows)]
pub fn list_drives() -> Vec<DriveInfo> {
    use std::sync::mpsc;
    use std::time::Instant;

    let roots = logical_drive_roots();
    let (tx, rx) = mpsc::channel::<(usize, DriveInfo)>();
    for (i, root) in roots.iter().enumerate() {
        let tx = tx.clone();
        let root = root.clone();
        std::thread::spawn(move || {
            let info = query_drive(&root);
            // The receiver may already have given up on us; that is fine.
            let _ = tx.send((i, info));
        });
    }
    drop(tx);

    let deadline = Instant::now() + QUERY_TIMEOUT;
    let mut results: Vec<Option<DriveInfo>> = vec![None; roots.len()];
    let mut received = 0;
    while received < roots.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok((i, info)) => {
                results[i] = Some(info);
                received += 1;
            }
            // Timed out, or every sender is gone without sending (cannot happen here).
            Err(_) => break,
        }
    }

    roots
        .into_iter()
        .zip(results)
        .map(|(root, res)| {
            res.unwrap_or_else(|| DriveInfo {
                root,
                kind: DriveKind::Unknown,
                label: String::new(),
                fs_name: String::new(),
                serial: None,
                total_bytes: None,
                free_bytes: None,
                available: false,
                device: None,
                mount_uri: None,
                can_unmount: false,
                can_eject: false,
                mounted: true,
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
pub fn list_drives() -> Vec<DriveInfo> {
    linux::list_drives()
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn list_drives() -> Vec<DriveInfo> {
    Vec::new()
}

/// Root paths of all logical drives (`C:\`, `D:\`, ...). Local, does not touch the drives.
#[cfg(windows)]
pub(crate) fn logical_drive_roots() -> Vec<PathBuf> {
    use windows::Win32::Storage::FileSystem::GetLogicalDriveStringsW;

    let mut buf = vec![0u16; 256];
    loop {
        // SAFETY: buf is valid for buf.len() UTF-16 units.
        let n = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
        if n == 0 {
            return Vec::new();
        }
        if n < buf.len() {
            buf.truncate(n);
            break;
        }
        buf.resize(n + 1, 0);
    }
    buf.split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(String::from_utf16_lossy(s)))
        .collect()
}

/// Runs every query for one drive. Failures leave the corresponding field empty.
#[cfg(windows)]
fn query_drive(root: &PathBuf) -> DriveInfo {
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    };
    use windows::core::PCWSTR;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;
    const DRIVE_NO_ROOT_DIR: u32 = 1;

    let wide = crate::to_wide(root);
    let raw = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
    let kind = match raw {
        DRIVE_NO_ROOT_DIR => DriveKind::NoRootDir,
        DRIVE_REMOVABLE => DriveKind::Removable,
        DRIVE_FIXED => DriveKind::Fixed,
        DRIVE_REMOTE => DriveKind::Network,
        DRIVE_CDROM => DriveKind::CdRom,
        DRIVE_RAMDISK => DriveKind::RamDisk,
        _ => DriveKind::Unknown,
    };

    let mut label_buf = [0u16; 261];
    let mut fs_buf = [0u16; 261];
    let mut serial = 0u32;
    let vol = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            Some(&mut label_buf),
            Some(&mut serial),
            None,
            None,
            Some(&mut fs_buf),
        )
    };
    let (label, fs_name, serial) = match vol {
        Ok(()) => (
            wide_to_string(&label_buf),
            wide_to_string(&fs_buf),
            Some(serial),
        ),
        // Empty optical drive, not-ready card reader, or a network share without info.
        Err(_) => (String::new(), String::new(), None),
    };

    let mut free_to_caller = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    let space = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_to_caller),
            Some(&mut total),
            Some(&mut total_free),
        )
    };
    let (total_bytes, free_bytes) = match space {
        Ok(()) => (Some(total), Some(free_to_caller)),
        Err(_) => (None, None),
    };

    DriveInfo {
        root: root.clone(),
        kind,
        label,
        fs_name,
        serial,
        total_bytes,
        free_bytes,
        available: kind != DriveKind::NoRootDir,
        device: None,
        mount_uri: None,
        can_unmount: false,
        can_eject: false,
        mounted: true,
    }
}

#[cfg(windows)]
fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn list_drives_includes_root_with_space() {
        let start = std::time::Instant::now();
        let drives = list_drives();
        assert!(
            start.elapsed() < QUERY_TIMEOUT * 4,
            "took {:?}",
            start.elapsed()
        );
        let root = drives
            .iter()
            .find(|d| d.root == std::path::Path::new("/"))
            .unwrap_or_else(|| panic!("/ missing from {drives:?}"));
        assert!(root.available);
        assert!(root.total_bytes.is_some_and(|t| t > 0));
        assert!(!root.label.is_empty());
        assert!(!root.fs_name.is_empty());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn list_drives_contains_system_drive() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let want = PathBuf::from(format!("{}\\", system.trim_end_matches('\\')));
        let drives = list_drives();
        let c = drives
            .iter()
            .find(|d| {
                d.root
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&want.to_string_lossy())
            })
            .unwrap_or_else(|| panic!("{} missing from {drives:?}", want.display()));
        assert!(c.available);
        assert!(c.total_bytes.is_some());
    }

    #[test]
    fn list_drives_returns_within_timeout_budget() {
        let start = std::time::Instant::now();
        let _ = list_drives();
        // All drives are queried in parallel; allow generous slack for slow machines.
        assert!(start.elapsed() < QUERY_TIMEOUT * 4);
    }
}
