//! Linux mount table support: `/proc/self/mountinfo`, sysfs, udev names and `statvfs`.
//!
//! Only `statvfs` can block (a dead network mount), so it runs on worker threads with a
//! shared deadline in [`list_drives`]. Everything else reads local kernel interfaces. Paths
//! are matched lexically: symlinks in a path are not followed, so no call can stall on a
//! network mount.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{CString, OsString};
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::{
    CloseBlockersReport, DriveInfo, DriveKind, MountBlocker, QUERY_TIMEOUT, UnmountOutcome,
};
use crate::files::fold_dev;
use crate::{Result, WinError};

const MOUNTINFO: &str = "/proc/self/mountinfo";
const SYS_DEV_BLOCK: &str = "/sys/dev/block";
const SYS_CLASS_BLOCK: &str = "/sys/class/block";
const BY_LABEL: &str = "/dev/disk/by-label";
const BY_UUID: &str = "/dev/disk/by-uuid";

/// Bounded timeout for `gio mount -li` discovery.
const GIO_LIST_TIMEOUT: Duration = Duration::from_millis(1200);
/// Bounded timeout for unmount / eject commands.
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(15);

/// File systems shown to the user. Anything not listed (proc, sysfs, tmpfs, overlay,
/// squashfs snaps, fuse.gvfsd-fuse, ...) is hidden.
const VISIBLE_FS: &[&str] = &[
    "ext2",
    "ext3",
    "ext4",
    "btrfs",
    "xfs",
    "f2fs",
    "jfs",
    "reiserfs",
    "vfat",
    "msdos",
    "exfat",
    "ntfs",
    "ntfs3",
    "fuseblk",
    "hfs",
    "hfsplus",
    "iso9660",
    "udf",
    "zfs",
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "fuse.sshfs",
];

const NETWORK_FS: &[&str] = &["nfs", "nfs4", "cifs", "smb3", "fuse.sshfs"];

/// One mount, with the octal escapes of the mount table decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mount {
    pub(crate) mount_point: PathBuf,
    pub(crate) major: u32,
    pub(crate) minor: u32,
    pub(crate) fs_type: String,
    /// Mount source: a device such as `/dev/sda2`, or a share such as `//host/share`.
    pub(crate) source: String,
}

/// Parses `/proc/self/mountinfo`. It is bytes, not text: the kernel escapes only space,
/// tab, newline and backslash, so a mount point may hold any other byte, valid UTF-8 or
/// not. Lines that do not parse are skipped.
pub(crate) fn parse_mountinfo(text: impl AsRef<[u8]>) -> Vec<Mount> {
    text.as_ref()
        .split(|&b| b == b'\n')
        .filter_map(parse_line)
        .collect()
}

/// One line: `id parent maj:min root mount-point options [tags...] - fstype source superopts`.
fn parse_line(line: &[u8]) -> Option<Mount> {
    let fields: Vec<&[u8]> = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|f| !f.is_empty())
        .collect();
    // The optional tags end with a lone `-`; searching from field 6 keeps a mount point
    // named `-` from being taken for it.
    let sep = 6 + fields.get(6..)?.iter().position(|f| *f == b"-")?;
    let devno = std::str::from_utf8(fields[2]).ok()?;
    let (major, minor) = devno.split_once(':')?;
    Some(Mount {
        mount_point: PathBuf::from(unescape(fields[4])),
        major: major.parse().ok()?,
        minor: minor.parse().ok()?,
        fs_type: String::from_utf8_lossy(fields.get(sep + 1)?).into_owned(),
        source: unescape(fields.get(sep + 2)?)
            .to_string_lossy()
            .into_owned(),
    })
}

/// Decodes `\ooo` octal escapes (space `\040`, tab `\011`, newline `\012`, backslash `\134`).
/// The result keeps every byte, so a non-UTF-8 mount point survives.
pub(crate) fn unescape(s: impl AsRef<[u8]>) -> OsString {
    let b = s.as_ref();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 4 <= b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let value = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            if value <= 255 {
                out.push(value as u8);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    OsString::from_vec(out)
}

/// Decodes udev's `\xHH` escapes used in `/dev/disk/by-*` names (`My\x20Disk` is `My Disk`).
pub(crate) fn decode_udev_name(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1] == b'x' {
            if let Some(v) = std::str::from_utf8(&b[i + 2..i + 4])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// glibc `makedev`: the `st_dev` value of a device with these numbers.
pub(crate) fn makedev(major: u32, minor: u32) -> u64 {
    let (ma, mi) = (u64::from(major), u64::from(minor));
    ((ma & 0xffff_f000) << 32)
        | ((ma & 0x0000_0fff) << 8)
        | ((mi & 0xffff_ff00) << 12)
        | (mi & 0xff)
}

fn is_visible_fs(fs: &str) -> bool {
    VISIBLE_FS.contains(&fs)
}

/// Mount points that belong to the system rather than to the user: boot, snaps, runtime
/// state. `/run/media`, `/media` and `/mnt` are where the user's disks appear.
fn is_system_mount_point(mp: &Path) -> bool {
    if ["/run/media", "/media", "/mnt"]
        .iter()
        .any(|p| mp.starts_with(p))
    {
        return false;
    }
    ["/boot", "/snap", "/var/snap", "/run"]
        .iter()
        .any(|p| mp.starts_with(p))
}

/// The mount that holds `path`: the one with the longest matching mount point (the topmost
/// one when several share it). Lexical: no filesystem access.
pub(crate) fn mount_for_path<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    let mut best: Option<&Mount> = None;
    for m in mounts {
        if !path.starts_with(&m.mount_point) {
            continue;
        }
        let longer_or_equal =
            best.is_none_or(|b| m.mount_point.as_os_str().len() >= b.mount_point.as_os_str().len());
        if longer_or_equal {
            best = Some(m);
        }
    }
    best
}

/// The mounts to list: the root and the home directory's mount always; otherwise a real
/// user-visible file system that is not a system mount, and at most one mount per device
/// (btrfs subvolumes and bind mounts repeat a device).
pub(crate) fn visible_mounts(all: &[Mount], home: Option<&Path>) -> Vec<Mount> {
    let home_mount = home
        .and_then(|h| mount_for_path(all, h))
        .map(|m| m.mount_point.clone());
    let pinned = |m: &Mount| {
        m.mount_point == Path::new("/") || home_mount.as_deref() == Some(m.mount_point.as_path())
    };
    let mut devices = HashSet::new();
    let mut out = Vec::new();
    for m in all {
        if pinned(m) {
            devices.insert((m.major, m.minor));
            out.push(m.clone());
            continue;
        }
        if !is_visible_fs(&m.fs_type)
            || is_system_mount_point(&m.mount_point)
            || !devices.insert((m.major, m.minor))
        {
            continue;
        }
        out.push(m.clone());
    }
    out
}

/// True for file systems served over the network.
pub(crate) fn is_network_fs(fs: &str) -> bool {
    NETWORK_FS.contains(&fs)
}

/// Kind of a mount: network file systems, optical discs (`iso9660`/`udf` on `/dev/sr*`),
/// removable or USB devices (per sysfs), and fixed disks otherwise.
pub(crate) fn kind_of(m: &Mount, sys_dev_block: &Path) -> DriveKind {
    if is_network_fs(&m.fs_type) {
        return DriveKind::Network;
    }
    if matches!(m.fs_type.as_str(), "iso9660" | "udf") && m.source.starts_with("/dev/sr") {
        return DriveKind::CdRom;
    }
    if m.major != 0 && device_is_removable(sys_dev_block, m.major, m.minor) {
        return DriveKind::Removable;
    }
    DriveKind::Fixed
}

/// True if the block device `major:minor` is removable or sits on a USB bus. A partition
/// takes the flag of its disk. `sys_dev_block` is normally `/sys/dev/block`.
pub(crate) fn device_is_removable(sys_dev_block: &Path, major: u32, minor: u32) -> bool {
    let Ok(real) = std::fs::canonicalize(sys_dev_block.join(format!("{major}:{minor}"))) else {
        return false;
    };
    if real
        .components()
        .any(|c| c.as_os_str().to_str().is_some_and(|s| s.starts_with("usb")))
    {
        return true;
    }
    let disk = if real.join("partition").exists() {
        real.parent()
    } else {
        Some(real.as_path())
    };
    disk.is_some_and(|d| {
        std::fs::read_to_string(d.join("removable")).is_ok_and(|s| s.trim() == "1")
    })
}

/// Mount points with a `statvfs` still running, process-wide.
static IN_FLIGHT: std::sync::Mutex<BTreeSet<PathBuf>> = std::sync::Mutex::new(BTreeSet::new());

/// A mount point's place in [`IN_FLIGHT`], given up on drop (when its query returns, or
/// when its thread could not be started).
pub(crate) struct InFlight(PathBuf);

impl InFlight {
    /// `None` while an earlier query of `path` has not returned.
    pub(crate) fn claim(path: &Path) -> Option<Self> {
        let mut set = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        set.insert(path.to_path_buf())
            .then(|| Self(path.to_path_buf()))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// Reads the mount table now.
fn read_mounts() -> io::Result<Vec<Mount>> {
    Ok(parse_mountinfo(std::fs::read(MOUNTINFO)?))
}

/// `(decoded name, device node)` for each link in a udev `/dev/disk/by-*` directory.
fn udev_links(dir: &str) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = decode_udev_name(&e.file_name().to_string_lossy());
            let node = std::fs::canonicalize(e.path()).ok()?;
            Some((name, node))
        })
        .collect()
}

/// The udev name (label or UUID) of the device a mount source names, if it has one.
fn udev_name_of(links: &[(String, PathBuf)], source: &str) -> Option<String> {
    if !source.starts_with("/dev/") {
        return None;
    }
    let node = std::fs::canonicalize(source).ok()?;
    links
        .iter()
        .find(|(_, dev)| *dev == node)
        .map(|(name, _)| name.clone())
}

/// Label shown when the volume has none: the mount point's last name, or `File System`
/// for `/`.
pub(crate) fn label_fallback(mount_point: &Path) -> String {
    mount_point
        .file_name()
        .filter(|_| mount_point != Path::new("/"))
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "File System".into())
}

/// Total and available bytes of the file system at `path` (`statvfs`). Can block on a dead
/// network mount: call it on a worker thread.
pub(crate) fn statvfs_space(path: &Path) -> io::Result<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `st` is a plain C struct, all-zero is a valid value; `c` is NUL-terminated.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let unit = (if st.f_frsize > 0 {
        st.f_frsize
    } else {
        st.f_bsize
    }) as u64;
    Ok((unit * st.f_blocks as u64, unit * st.f_bavail as u64))
}

/// Maximum bytes read from a helper command's stdout or stderr (4 MiB).
const MAX_CMD_OUTPUT: u64 = 4 * 1024 * 1024;

/// Runs a command with argument vectors (never a shell) and a hard timeout, capturing stdout
/// and stderr on helper threads with bounded byte reads + lossy UTF-8 conversion so non-UTF-8
/// volume labels or mount names never discard the whole output.
pub(crate) fn run_cmd_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<(bool, String, String)> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let (out_tx, out_rx) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        let _ = std::thread::Builder::new()
            .name("forge-cmd-out".into())
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout.take(MAX_CMD_OUTPUT).read_to_end(&mut buf);
                let _ = out_tx.send(String::from_utf8_lossy(&buf).into_owned());
            });
    } else {
        let _ = out_tx.send(String::new());
    }

    let (err_tx, err_rx) = mpsc::channel();
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("forge-cmd-err".into())
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.take(MAX_CMD_OUTPUT).read_to_end(&mut buf);
                let _ = err_tx.send(String::from_utf8_lossy(&buf).into_owned());
            });
    } else {
        let _ = err_tx.send(String::new());
    }

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{program} timed out after {} ms", timeout.as_millis()),
                ));
            }
            Err(e) => return Err(e),
        }
    };
    let stdout = out_rx
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_default();
    let stderr = err_rx
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_default();
    Ok((status.success(), stdout, stderr))
}

/// The GVFS FUSE mount directory (`$XDG_RUNTIME_DIR/gvfs`, falling back to `/run/user/<uid>/gvfs`).
pub(crate) fn gvfs_root_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return dir.join("gvfs");
    }
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/run/user/{uid}/gvfs"))
}

/// One mount reported by `gio mount -li`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GioMount {
    pub(crate) name: String,
    pub(crate) uri: String,
    pub(crate) default_location: Option<String>,
    pub(crate) unix_device: Option<String>,
    pub(crate) can_unmount: bool,
    pub(crate) can_eject: bool,
    pub(crate) is_removable: bool,
}

/// One present-but-unmounted removable/device volume reported by `gio mount -li`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GioVolume {
    pub(crate) name: String,
    pub(crate) unix_device: Option<String>,
    pub(crate) activation_root: Option<String>,
    pub(crate) can_mount: bool,
    pub(crate) can_eject: bool,
    pub(crate) is_removable: bool,
}

/// Combined result of parsing `gio mount -li`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GioDiscovery {
    pub(crate) mounts: Vec<GioMount>,
    pub(crate) unmounted_volumes: Vec<GioVolume>,
}

/// Parses `gio mount -li` into mounts only (convenience wrapper).
#[cfg(test)]
pub(crate) fn parse_gio_mount_li(text: &str) -> Vec<GioMount> {
    parse_gio_mount_li_full(text).mounts
}

/// Parses the tree output of `gio mount -li` into both active [`GioMount`]s and
/// present-but-unmounted removable [`GioVolume`]s.
pub(crate) fn parse_gio_mount_li_full(text: &str) -> GioDiscovery {
    #[derive(Default)]
    struct DriveCtx {
        indent: usize,
        is_removable: bool,
        can_eject: bool,
    }
    #[derive(Default)]
    struct VolCtx {
        indent: usize,
        name: String,
        unix_device: Option<String>,
        activation_root: Option<String>,
        can_mount: bool,
        can_eject: bool,
        is_removable: bool,
        has_mount: bool,
    }

    let mut out = GioDiscovery::default();
    let mut drive: Option<DriveCtx> = None;
    let mut vol: Option<VolCtx> = None;
    let mut current_mount: Option<(usize, GioMount)> = None;

    let flush_mount = |cur: &mut Option<(usize, GioMount)>, mounts: &mut Vec<GioMount>| {
        if let Some((_, m)) = cur.take() {
            mounts.push(m);
        }
    };
    let flush_vol = |cur: &mut Option<VolCtx>, vols: &mut Vec<GioVolume>| {
        if let Some(v) = cur.take()
            && !v.has_mount
            && v.can_mount
            && (v.is_removable
                || v.activation_root
                    .as_deref()
                    .is_some_and(|u| !u.starts_with("file://")))
        {
            vols.push(GioVolume {
                name: v.name,
                unix_device: v.unix_device,
                activation_root: v.activation_root,
                can_mount: v.can_mount,
                can_eject: v.can_eject,
                is_removable: v.is_removable,
            });
        }
    };

    for raw_line in text.lines() {
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with("Drive(") && line.contains("):") {
            flush_mount(&mut current_mount, &mut out.mounts);
            flush_vol(&mut vol, &mut out.unmounted_volumes);
            drive = Some(DriveCtx {
                indent,
                ..Default::default()
            });
            continue;
        }
        if line.starts_with("Volume(")
            && let Some((_, rest)) = line.split_once("):")
        {
            flush_mount(&mut current_mount, &mut out.mounts);
            flush_vol(&mut vol, &mut out.unmounted_volumes);
            if drive.as_ref().is_some_and(|d| indent <= d.indent) {
                drive = None;
            }
            vol = Some(VolCtx {
                indent,
                name: rest.trim().to_string(),
                is_removable: drive.as_ref().is_some_and(|d| d.is_removable),
                can_eject: drive.as_ref().is_some_and(|d| d.can_eject),
                ..Default::default()
            });
            continue;
        }
        if line.starts_with("Mount(")
            && let Some((_, rest)) = line.split_once("):")
        {
            flush_mount(&mut current_mount, &mut out.mounts);
            if vol.as_ref().is_some_and(|v| indent <= v.indent) {
                flush_vol(&mut vol, &mut out.unmounted_volumes);
            }
            if drive.as_ref().is_some_and(|d| indent <= d.indent) {
                drive = None;
            }
            if let Some(ref mut v) = vol {
                v.has_mount = true;
            }
            if let Some((name, uri)) = rest.rsplit_once(" -> ") {
                let name = name.trim().to_string();
                let uri = uri.trim().to_string();
                if !uri.is_empty() {
                    let is_removable = drive.as_ref().is_some_and(|d| d.is_removable)
                        || vol.as_ref().is_some_and(|v| v.is_removable);
                    let can_eject = drive.as_ref().is_some_and(|d| d.can_eject)
                        || vol.as_ref().is_some_and(|v| v.can_eject);
                    let unix_device = vol.as_ref().and_then(|v| v.unix_device.clone());
                    current_mount = Some((
                        indent,
                        GioMount {
                            name,
                            uri,
                            default_location: None,
                            unix_device,
                            can_unmount: false,
                            can_eject,
                            is_removable,
                        },
                    ));
                }
            }
            continue;
        }

        if let Some((m_indent, ref mut m)) = current_mount {
            if indent > m_indent {
                if let Some(val) = line.strip_prefix("default_location=") {
                    let v = val.trim();
                    if !v.is_empty() {
                        m.default_location = Some(v.to_string());
                    }
                } else if line == "can_unmount=1" {
                    m.can_unmount = true;
                } else if line == "can_eject=1" {
                    m.can_eject = true;
                }
                continue;
            } else {
                flush_mount(&mut current_mount, &mut out.mounts);
            }
        }

        if let Some(ref mut v) = vol {
            if indent > v.indent {
                if let Some(val) = line.strip_prefix("unix-device:") {
                    let dev = val.trim().trim_matches('\'').trim_matches('"');
                    if !dev.is_empty() {
                        v.unix_device = Some(dev.to_string());
                    }
                } else if let Some(val) = line.strip_prefix("activation_root=") {
                    let uri = val.trim();
                    if !uri.is_empty() {
                        v.activation_root = Some(uri.to_string());
                    }
                } else if line == "can_mount=1" {
                    v.can_mount = true;
                } else if line == "can_eject=1" {
                    v.can_eject = true;
                }
                continue;
            } else {
                flush_vol(&mut vol, &mut out.unmounted_volumes);
            }
        }

        if let Some(ref mut d) = drive {
            if indent > d.indent {
                if line == "is_removable=1" || line == "is_media_removable=1" {
                    d.is_removable = true;
                } else if line == "can_eject=1" {
                    d.can_eject = true;
                }
            } else {
                drive = None;
            }
        }
    }

    flush_mount(&mut current_mount, &mut out.mounts);
    flush_vol(&mut vol, &mut out.unmounted_volumes);
    out
}

/// Percent-decodes a URI component into raw bytes (preserving non-UTF-8 bytes if any).
pub(crate) fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Decodes a `file:///...` URI to a local [`PathBuf`].
pub(crate) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .or_else(|| uri.strip_prefix("FILE://"))?;
    let path_part = if rest.starts_with('/') {
        rest
    } else if let Some(stripped) = rest.strip_prefix("localhost/") {
        return Some(PathBuf::from(OsString::from_vec(
            std::iter::once(b'/')
                .chain(percent_decode_bytes(stripped))
                .collect(),
        )));
    } else {
        return None;
    };
    let bytes = percent_decode_bytes(path_part);
    // Strip trailing slash except for root "/".
    let trimmed = if bytes.len() > 1 && bytes.ends_with(b"/") {
        &bytes[..bytes.len() - 1]
    } else {
        &bytes[..]
    };
    Some(PathBuf::from(OsString::from_vec(trimmed.to_vec())))
}

/// Parsed metadata from a GVFS FUSE mount directory name (inside `/run/user/$uid/gvfs/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GvfsDirInfo {
    pub(crate) scheme: String,
    pub(crate) kind: DriveKind,
    pub(crate) label: String,
    pub(crate) fs_name: String,
    pub(crate) uri: String,
    pub(crate) params: HashMap<String, String>,
}

/// Parses a GVFS FUSE entry name like `smb-share:server=nas,share=photos`,
/// `sftp:host=example.com,user=alice`, `mtp:host=Google_Pixel_7`, `ftp:host=...`.
pub(crate) fn parse_gvfs_dir_name(name: &str) -> Option<GvfsDirInfo> {
    let (scheme, kv_part) = name.split_once(':')?;
    if scheme.is_empty() || kv_part.is_empty() {
        return None;
    }
    let mut params = HashMap::new();
    for pair in kv_part.split(',') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = String::from_utf8_lossy(&percent_decode_bytes(v)).into_owned();
            params.insert(k.to_string(), decoded);
        }
    }
    let host = params
        .get("server")
        .or_else(|| params.get("host"))
        .cloned()
        .unwrap_or_default();
    let user = params.get("user").cloned().filter(|u| !u.is_empty());
    let port = params.get("port").cloned().filter(|p| !p.is_empty());

    let authority = |h: &str| {
        let mut s = String::new();
        if let Some(u) = &user {
            s.push_str(&crate::shell::linux::percent_encode(u.as_bytes(), false));
            s.push('@');
        }
        // Keep IPv6 brackets/colons as-is; encode other host characters if needed.
        if h.starts_with('[') && h.ends_with(']') {
            s.push_str(h);
        } else {
            s.push_str(&crate::shell::linux::percent_encode(h.as_bytes(), false));
        }
        if let Some(p) = &port {
            s.push(':');
            s.push_str(p);
        }
        s
    };

    match scheme {
        "smb-share" => {
            let share = params.get("share").cloned().unwrap_or_default();
            if host.is_empty() || share.is_empty() {
                return None;
            }
            let label = format!("{share} on {host}");
            let enc_share = crate::shell::linux::percent_encode(share.as_bytes(), false);
            let uri = format!("smb://{}/{enc_share}", authority(&host));
            Some(GvfsDirInfo {
                scheme: "smb".into(),
                kind: DriveKind::Network,
                label,
                fs_name: "gvfs-smb".into(),
                uri,
                params,
            })
        }
        "sftp" => {
            if host.is_empty() {
                return None;
            }
            let label = match &user {
                Some(u) => format!("{u}@{host} (SFTP)"),
                None => format!("{host} (SFTP)"),
            };
            let uri = format!("sftp://{}/", authority(&host));
            Some(GvfsDirInfo {
                scheme: "sftp".into(),
                kind: DriveKind::Network,
                label,
                fs_name: "gvfs-sftp".into(),
                uri,
                params,
            })
        }
        "ftp" => {
            if host.is_empty() {
                return None;
            }
            let label = match &user {
                Some(u) => format!("{u}@{host} (FTP)"),
                None => format!("{host} (FTP)"),
            };
            let uri = format!("ftp://{}/", authority(&host));
            Some(GvfsDirInfo {
                scheme: "ftp".into(),
                kind: DriveKind::Network,
                label,
                fs_name: "gvfs-ftp".into(),
                uri,
                params,
            })
        }
        "dav" => {
            if host.is_empty() {
                return None;
            }
            let ssl = params.get("ssl").is_some_and(|v| v == "true");
            let proto = if ssl { "davs" } else { "dav" };
            let prefix = params.get("prefix").cloned().unwrap_or_default();
            let enc_prefix = crate::shell::linux::percent_encode(prefix.as_bytes(), true);
            let label = format!("{host} (WebDAV)");
            let uri = format!("{proto}://{}{enc_prefix}", authority(&host));
            Some(GvfsDirInfo {
                scheme: proto.into(),
                kind: DriveKind::Network,
                label,
                fs_name: "gvfs-dav".into(),
                uri,
                params,
            })
        }
        "mtp" => {
            let raw_host = params.get("host").cloned().unwrap_or_default();
            let friendly = raw_host.replace('_', " ");
            let label = if friendly.is_empty() {
                "MTP Device".into()
            } else {
                friendly
            };
            let enc_host = crate::shell::linux::percent_encode(raw_host.as_bytes(), false);
            let uri = format!("mtp://{enc_host}/");
            Some(GvfsDirInfo {
                scheme: "mtp".into(),
                kind: DriveKind::Removable,
                label,
                fs_name: "gvfs-mtp".into(),
                uri,
                params,
            })
        }
        "gphoto2" => {
            let raw_host = params.get("host").cloned().unwrap_or_default();
            let label = if raw_host.is_empty() {
                "Camera".into()
            } else {
                format!("Camera ({})", raw_host.replace('_', " "))
            };
            let enc_host = crate::shell::linux::percent_encode(raw_host.as_bytes(), false);
            let uri = format!("gphoto2://{enc_host}/");
            Some(GvfsDirInfo {
                scheme: "gphoto2".into(),
                kind: DriveKind::Removable,
                label,
                fs_name: "gvfs-gphoto2".into(),
                uri,
                params,
            })
        }
        "afc" => {
            let raw_host = params.get("host").cloned().unwrap_or_default();
            let enc_host = crate::shell::linux::percent_encode(raw_host.as_bytes(), false);
            let uri = format!("afc://{enc_host}/");
            Some(GvfsDirInfo {
                scheme: "afc".into(),
                kind: DriveKind::Removable,
                label: "Apple Device".into(),
                fs_name: "gvfs-afc".into(),
                uri,
                params,
            })
        }
        "nfs" => {
            if host.is_empty() {
                return None;
            }
            let uri = format!("nfs://{}/", authority(&host));
            Some(GvfsDirInfo {
                scheme: "nfs".into(),
                kind: DriveKind::Network,
                label: format!("{host} (NFS)"),
                fs_name: "gvfs-nfs".into(),
                uri,
                params,
            })
        }
        "google-drive" | "onedrive" => {
            let label = match (&user, &host) {
                (Some(u), h) if !h.is_empty() => format!("{u}@{h}"),
                (_, h) if !h.is_empty() => h.clone(),
                _ => scheme.to_string(),
            };
            let uri = format!("{scheme}://{}/", authority(&host));
            Some(GvfsDirInfo {
                scheme: scheme.into(),
                kind: DriveKind::Network,
                label,
                fs_name: format!("gvfs-{scheme}"),
                uri,
                params,
            })
        }
        _ => None,
    }
}

/// Extracts `(optional_user, host_without_brackets_or_port)` from a URI authority, handling
/// bracketed IPv6 addresses (`[fe80::1]:22`) cleanly before splitting `:port`.
fn split_authority_user_host(auth: &str) -> (Option<&str>, &str) {
    let (user, host_port) = match auth.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, auth),
    };
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        match after_open.split_once(']') {
            Some((ipv6, _)) => ipv6,
            None => host_port,
        }
    } else {
        host_port.split_once(':').map_or(host_port, |(h, _)| h)
    };
    (user, host)
}

/// Checks whether a [`GioMount`] matches a parsed GVFS FUSE directory entry.
fn gio_matches_gvfs_dir(gio: &GioMount, dir: &GvfsDirInfo) -> bool {
    let uri = gio.default_location.as_deref().unwrap_or(&gio.uri);
    let uri_lower = uri.to_ascii_lowercase();
    let expected_prefix = format!("{}://", dir.scheme);
    if !uri_lower.starts_with(&expected_prefix) {
        return false;
    }
    let rest = &uri[expected_prefix.len()..];
    let decoded_rest = String::from_utf8_lossy(&percent_decode_bytes(rest)).to_ascii_lowercase();

    match dir.scheme.as_str() {
        "smb" => {
            let host = dir
                .params
                .get("server")
                .map(|s| s.trim_matches(['[', ']']).to_ascii_lowercase())
                .unwrap_or_default();
            let share = dir
                .params
                .get("share")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let (auth, path) = decoded_rest.split_once('/').unwrap_or((&decoded_rest, ""));
            let (_, auth_host) = split_authority_user_host(auth);
            let uri_share = path.split('/').next().unwrap_or_default();
            auth_host == host && uri_share == share
        }
        "sftp" | "ftp" | "dav" | "davs" | "nfs" => {
            let host = dir
                .params
                .get("host")
                .map(|s| s.trim_matches(['[', ']']).to_ascii_lowercase())
                .unwrap_or_default();
            let auth = decoded_rest.split('/').next().unwrap_or_default();
            let (uri_user, auth_host) = split_authority_user_host(auth);
            if auth_host != host {
                return false;
            }
            if let Some(dir_user) = dir.params.get("user")
                && let Some(u) = uri_user
            {
                return u.eq_ignore_ascii_case(dir_user);
            }
            true
        }
        "mtp" | "gphoto2" | "afc" => {
            let host = dir
                .params
                .get("host")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let uri_trimmed = decoded_rest.trim_end_matches('/');
            !host.is_empty()
                && (uri_trimmed == host
                    || uri_trimmed
                        .strip_prefix(&host)
                        .is_some_and(|tail| tail.starts_with('/')))
        }
        _ => false,
    }
}

/// Runs `gio mount -li` with a short bounded timeout. Returns an empty discovery when `gio`
/// is absent or times out, so drive listing never fails or stalls without GVFS.
fn query_gio_discovery() -> GioDiscovery {
    match run_cmd_timeout("gio", &["mount", "-li"], GIO_LIST_TIMEOUT) {
        Ok((true, stdout, _)) => parse_gio_mount_li_full(&stdout),
        Ok((false, _, stderr)) => {
            tracing::debug!("gio mount -li failed: {}", stderr.trim());
            GioDiscovery::default()
        }
        Err(e) => {
            tracing::debug!("gio mount -li unavailable: {e}");
            GioDiscovery::default()
        }
    }
}

/// Scans `gvfs_root` (e.g. `/run/user/1000/gvfs`) and combines entries with metadata from
/// `gio_mounts` to produce [`DriveInfo`] items for GVFS network shares and MTP/camera devices.
pub(crate) fn discover_gvfs_drives(gvfs_root: &Path, gio_mounts: &[GioMount]) -> Vec<DriveInfo> {
    let Ok(entries) = std::fs::read_dir(gvfs_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let name_str = fname.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if let Some(parsed) = parse_gvfs_dir_name(&name_str) {
            let matched_gio = gio_mounts.iter().find(|g| gio_matches_gvfs_dir(g, &parsed));
            let label = matched_gio
                .map(|g| g.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or(parsed.label);
            let mount_uri = matched_gio
                .map(|g| g.uri.clone())
                .unwrap_or(parsed.uri);
            let can_eject = matched_gio.is_some_and(|g| g.can_eject);
            out.push(DriveInfo {
                root: path,
                kind: parsed.kind,
                label,
                fs_name: parsed.fs_name,
                serial: None,
                total_bytes: None,
                free_bytes: None,
                available: true,
                device: Some(mount_uri.clone()),
                mount_uri: Some(mount_uri),
                can_unmount: true,
                can_eject,
                mounted: true,
            });
        } else if path.is_dir() {
            // Unknown GVFS backend mounted under gvfs/; expose it conservatively.
            out.push(DriveInfo {
                root: path,
                kind: DriveKind::Network,
                label: name_str.into_owned(),
                fs_name: "gvfs".into(),
                serial: None,
                total_bytes: None,
                free_bytes: None,
                available: true,
                device: None,
                mount_uri: None,
                can_unmount: true,
                can_eject: false,
                mounted: true,
            });
        }
    }
    out.sort_by(|a, b| a.root.cmp(&b.root));
    out
}

/// Every drive of the system, with the space of each (see [`super::list_drives`]).
pub(crate) fn list_drives() -> Vec<DriveInfo> {
    let all = match read_mounts() {
        Ok(all) => all,
        Err(e) => {
            tracing::warn!(error = %e, "cannot read the mount table");
            return Vec::new();
        }
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home_mount = home
        .as_deref()
        .and_then(|h| mount_for_path(&all, h))
        .map(|m| m.mount_point.clone());
    let mounts = visible_mounts(&all, home.as_deref());
    let labels = udev_links(BY_LABEL);
    let sys = Path::new(SYS_DEV_BLOCK);
    let gio_discovery = query_gio_discovery();
    let gio_mounts = &gio_discovery.mounts;

    // Index `file://` gio mounts by local path to enrich mountinfo entries with ejectability.
    let gio_local: HashMap<PathBuf, &GioMount> = gio_mounts
        .iter()
        .filter_map(|g| {
            let uri = g.default_location.as_deref().unwrap_or(&g.uri);
            Some((file_uri_to_path(uri)?, g))
        })
        .collect();

    let mut infos: Vec<DriveInfo> = mounts
        .iter()
        .map(|m| {
            let is_core = m.mount_point == Path::new("/")
                || home_mount.as_deref() == Some(m.mount_point.as_path());
            let gio = gio_local.get(&m.mount_point).copied();
            let mut kind = kind_of(m, sys);
            if kind == DriveKind::Fixed && gio.is_some_and(|g| g.is_removable) {
                kind = DriveKind::Removable;
            }
            let udev_label = udev_name_of(&labels, &m.source).filter(|l| !l.is_empty());
            let label = udev_label
                .or_else(|| {
                    (!is_core)
                        .then(|| gio.map(|g| g.name.clone()).filter(|n| !n.is_empty()))
                        .flatten()
                })
                .unwrap_or_else(|| label_fallback(&m.mount_point));
            let user_media_mount = ["/run/media", "/media", "/mnt"]
                .iter()
                .any(|p| m.mount_point.starts_with(p));
            let can_unmount = !is_core
                && (kind == DriveKind::Removable
                    || kind == DriveKind::Network
                    || kind == DriveKind::CdRom
                    || user_media_mount
                    || gio.is_some_and(|g| g.can_unmount));
            let can_eject = !is_core
                && (kind == DriveKind::Removable
                    || kind == DriveKind::CdRom
                    || gio.is_some_and(|g| g.can_eject));
            DriveInfo {
                root: m.mount_point.clone(),
                kind,
                label,
                fs_name: m.fs_type.clone(),
                serial: Some(fold_dev(makedev(m.major, m.minor))),
                total_bytes: None,
                free_bytes: None,
                available: true,
                device: (!m.source.is_empty()).then(|| m.source.clone()),
                mount_uri: gio.map(|g| g.uri.clone()),
                can_unmount,
                can_eject,
                mounted: true,
            }
        })
        .collect();

    // Append GVFS mounts (SMB, SFTP, FTP, MTP, gphoto2, WebDAV, etc.) without duplicates.
    let seen_roots: HashSet<PathBuf> = infos.iter().map(|d| d.root.clone()).collect();
    let canonical_dev = |dev: &str| -> String {
        if dev.starts_with("/dev/") {
            std::fs::canonicalize(dev)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| dev.to_string())
        } else {
            dev.to_string()
        }
    };
    let mounted_devices: HashSet<String> = infos
        .iter()
        .filter_map(|d| d.device.as_deref())
        .map(canonical_dev)
        .collect();
    let gvfs_root = gvfs_root_dir();
    for gvfs_drive in discover_gvfs_drives(&gvfs_root, gio_mounts) {
        if !seen_roots.contains(&gvfs_drive.root) {
            infos.push(gvfs_drive);
        }
    }

    // Append present-but-unmounted removable volumes (USB sticks, SD cards, MTP phones)
    // so users can click them in the sidebar to mount.
    let unmounted_start = infos.len();
    for vol in &gio_discovery.unmounted_volumes {
        if vol
            .unix_device
            .as_deref()
            .is_some_and(|dev| mounted_devices.contains(&canonical_dev(dev)))
        {
            continue;
        }
        let synthetic_root = vol
            .unix_device
            .as_deref()
            .or(vol.activation_root.as_deref())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&vol.name));
        if seen_roots.contains(&synthetic_root) {
            continue;
        }
        infos.push(DriveInfo {
            root: synthetic_root,
            kind: DriveKind::Removable,
            label: vol.name.clone(),
            fs_name: String::new(),
            serial: None,
            total_bytes: None,
            free_bytes: None,
            available: true,
            device: vol.unix_device.clone(),
            mount_uri: vol.activation_root.clone(),
            can_unmount: false,
            can_eject: vol.can_eject,
            mounted: false,
        });
    }

    // One thread per mount, one shared deadline. Only mounted entries get `statvfs`.
    let (tx, rx) = mpsc::channel::<(usize, io::Result<(u64, u64)>)>();
    let mut asked = 0;
    for (i, info) in infos[..unmounted_start].iter().enumerate() {
        let path = info.root.clone();
        let Some(guard) = InFlight::claim(&path) else {
            continue;
        };
        let tx = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("forge-statvfs".into())
            .spawn(move || {
                let space = statvfs_space(&path);
                drop(guard);
                // The receiver may have given up already; that is fine.
                let _ = tx.send((i, space));
            });
        if spawned.is_ok() {
            asked += 1;
        }
    }
    drop(tx);
    let deadline = Instant::now() + QUERY_TIMEOUT;
    let mut answered = vec![false; unmounted_start];
    let mut received = 0;
    while received < asked {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok((i, space)) = rx.recv_timeout(remaining) else {
            break;
        };
        answered[i] = true;
        received += 1;
        if let Ok((total, free)) = space
            && total > 0
        {
            infos[i].total_bytes = Some(total);
            infos[i].free_bytes = Some(free);
        }
    }
    for (info, done) in infos[..unmounted_start].iter_mut().zip(answered) {
        if !done {
            info.available = false;
        }
    }
    infos
}

/// Mount points of the visible mounts (including active GVFS mounts), for the drive watcher.
/// `None` if the mount table cannot be read (the caller keeps its previous state).
pub(crate) fn mount_roots() -> Option<BTreeSet<PathBuf>> {
    let all = read_mounts().ok()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut roots: BTreeSet<PathBuf> = visible_mounts(&all, home.as_deref())
        .into_iter()
        .map(|m| m.mount_point)
        .collect();
    if let Ok(entries) = std::fs::read_dir(gvfs_root_dir()) {
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                roots.insert(entry.path());
            }
        }
    }
    Some(roots)
}

/// One external command to execute without a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnmountCommand {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

/// Ordered commands for safely unmounting and optionally powering off a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnmountPlan {
    pub(crate) primary: UnmountCommand,
    pub(crate) fallback: Option<UnmountCommand>,
    pub(crate) power_off: Option<UnmountCommand>,
}

/// Resolves a partition block device (e.g. `/dev/sdb1`) to its parent whole-disk device
/// (`/dev/sdb`) via `/sys/class/block`, falling back to `device` when not a partition.
pub(crate) fn resolve_whole_disk_device(device: &str, sys_class_block: &Path) -> String {
    let Some(name) = device.strip_prefix("/dev/") else {
        return device.to_string();
    };
    if name.is_empty() || name.contains('/') {
        return device.to_string();
    }
    let entry = sys_class_block.join(name);
    if !entry.join("partition").exists() {
        return device.to_string();
    }
    let Ok(real) = std::fs::canonicalize(&entry) else {
        return device.to_string();
    };
    real.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.contains('/'))
        .map(|parent| format!("/dev/{parent}"))
        .unwrap_or_else(|| device.to_string())
}

fn is_remote_or_device_uri(uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    !lower.starts_with("file://") && lower.contains("://")
}

/// Builds the exact argument-vector plan for unmounting / safely ejecting a mount.
/// Pure and testable; never constructs shell strings.
#[cfg(test)]
pub(crate) fn build_unmount_plan(
    root: &Path,
    mount_uri: Option<&str>,
    device: Option<&str>,
    eject: bool,
    gvfs_root: Option<&Path>,
    power_off_device: Option<&str>,
) -> std::result::Result<UnmountPlan, String> {
    build_unmount_plan_with_options(root, mount_uri, device, eject, false, gvfs_root, power_off_device)
}

/// Builds the exact argument-vector plan for unmounting / safely ejecting a mount, with
/// optional `force` (lazy/force unmount for busy drives).
pub(crate) fn build_unmount_plan_with_options(
    root: &Path,
    mount_uri: Option<&str>,
    device: Option<&str>,
    eject: bool,
    force: bool,
    gvfs_root: Option<&Path>,
    power_off_device: Option<&str>,
) -> std::result::Result<UnmountPlan, String> {
    if !root.is_absolute() || root == Path::new("/") {
        return Err(format!("refusing to unmount {}", root.display()));
    }
    let root_str = root.to_string_lossy().into_owned();
    let in_gvfs = gvfs_root.is_some_and(|g| root.starts_with(g) && root != g);
    let remote_uri = mount_uri
        .map(str::trim)
        .filter(|u| !u.is_empty() && is_remote_or_device_uri(u));

    let gio_unmount_args = |flag: &str, target: String| -> Vec<String> {
        let mut args = vec!["mount".into(), flag.into()];
        if force {
            args.push("-f".into());
        }
        args.push("--".into());
        args.push(target);
        args
    };

    if in_gvfs || remote_uri.is_some() {
        let target = remote_uri.unwrap_or(&root_str).to_string();
        let primary = UnmountCommand {
            program: "gio".into(),
            args: gio_unmount_args("-u", target),
        };
        let fallback = remote_uri.map(|_| UnmountCommand {
            program: "gio".into(),
            args: gio_unmount_args("-u", root_str),
        });
        return Ok(UnmountPlan {
            primary,
            fallback,
            power_off: None,
        });
    }

    let block_dev = device
        .map(str::trim)
        .filter(|d| d.starts_with("/dev/") && !d.chars().any(char::is_control));

    if let Some(dev) = block_dev {
        let mut udisks_args = vec!["unmount".into()];
        if force {
            udisks_args.push("--force".into());
        }
        udisks_args.push("--no-user-interaction".into());
        udisks_args.push("-b".into());
        udisks_args.push(dev.to_string());

        let primary = UnmountCommand {
            program: "udisksctl".into(),
            args: udisks_args,
        };
        let fallback = Some(UnmountCommand {
            program: "gio".into(),
            args: gio_unmount_args(if eject { "-e" } else { "-u" }, root_str),
        });
        let power_off = eject.then(|| UnmountCommand {
            program: "udisksctl".into(),
            args: vec![
                "power-off".into(),
                "--no-user-interaction".into(),
                "-b".into(),
                power_off_device.unwrap_or(dev).to_string(),
            ],
        });
        return Ok(UnmountPlan {
            primary,
            fallback,
            power_off,
        });
    }

    Ok(UnmountPlan {
        primary: UnmountCommand {
            program: "gio".into(),
            args: gio_unmount_args(if eject { "-e" } else { "-u" }, root_str),
        },
        fallback: None,
        power_off: None,
    })
}

fn friendly_unmount_error(stderr: &str, default_msg: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("target is busy")
        || lower.contains("device or resource busy")
        || lower.contains("is busy")
        || lower.contains("in use")
    {
        return "The drive is in use. Close any open files or terminals using it and try again."
            .into();
    }
    if lower.contains("not authorized") || lower.contains("permission denied") {
        return "Permission denied while unmounting this drive.".into();
    }
    stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(default_msg)
        .to_string()
}

/// Parses `Mounted /dev/sdb1 at /run/media/zuhu/MY_USB.` from `udisksctl mount` stdout.
pub(crate) fn parse_udisksctl_mount_output(stdout: &str) -> Option<PathBuf> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some((_, rest)) = trimmed.split_once(" at ") {
            let trimmed_rest = rest.trim();
            let path = trimmed_rest.strip_suffix('.').unwrap_or(trimmed_rest);
            if path.starts_with('/') {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

/// Mounts a present-but-unmounted removable block device (`/dev/sdb1`) or GVFS activation URI
/// (`mtp://...`, `gphoto2://...`) and returns its mounted local path.
pub(crate) fn mount_drive(
    device: Option<&str>,
    activation_uri: Option<&str>,
) -> Result<PathBuf> {
    if let Some(dev) = device
        .map(str::trim)
        .filter(|d| d.starts_with("/dev/") && !d.chars().any(char::is_control))
    {
        let canonical_target = std::fs::canonicalize(dev).ok();
        let find_mounted = || -> Option<PathBuf> {
            read_mounts().ok().and_then(|all| {
                all.into_iter()
                    .find(|m| {
                        m.source == dev
                            || (canonical_target.is_some()
                                && m.source.starts_with("/dev/")
                                && std::fs::canonicalize(&m.source).ok() == canonical_target)
                    })
                    .map(|m| m.mount_point)
            })
        };
        match run_cmd_timeout(
            "udisksctl",
            &["mount", "--no-user-interaction", "-b", dev],
            UNMOUNT_TIMEOUT,
        ) {
            Ok((true, stdout, _)) => {
                if let Some(mp) = parse_udisksctl_mount_output(&stdout).or_else(find_mounted) {
                    return Ok(mp);
                }
                return Err(WinError::Api {
                    op: "mount drive",
                    code: 0,
                    message: format!("mounted {dev}, but its mount folder was not found"),
                });
            }
            Ok((false, _, stderr)) => {
                let lower = stderr.to_ascii_lowercase();
                if lower.contains("already mounted")
                    && let Some(mp) = find_mounted()
                {
                    return Ok(mp);
                }
                return Err(WinError::Api {
                    op: "mount drive",
                    code: 0,
                    message: friendly_unmount_error(&stderr, "could not mount drive"),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // udisksctl absent: fall back to gio mount -d <dev>.
                match run_cmd_timeout("gio", &["mount", "-d", dev], UNMOUNT_TIMEOUT) {
                    Ok((true, _, _)) => {
                        if let Some(mp) = find_mounted() {
                            return Ok(mp);
                        }
                        return Err(WinError::Api {
                            op: "gio mount",
                            code: 0,
                            message: format!("mounted {dev}, but its mount folder was not found"),
                        });
                    }
                    Ok((false, _, stderr)) => {
                        return Err(WinError::Api {
                            op: "gio mount",
                            code: 0,
                            message: friendly_unmount_error(&stderr, "could not mount drive"),
                        });
                    }
                    Err(e) => {
                        return Err(WinError::Api {
                            op: "mount drive",
                            code: 0,
                            message: e.to_string(),
                        });
                    }
                }
            }
            Err(e) => {
                return Err(WinError::Api {
                    op: "mount drive",
                    code: 0,
                    message: e.to_string(),
                });
            }
        }
    }

    if let Some(uri) = activation_uri
        .map(str::trim)
        .filter(|u| !u.is_empty() && !u.chars().any(char::is_control))
    {
        match run_cmd_timeout("gio", &["mount", "--", uri], UNMOUNT_TIMEOUT) {
            Ok((true, _, _)) => {}
            Ok((false, _, stderr))
                if stderr.to_ascii_lowercase().contains("already mounted") => {}
            Ok((false, _, stderr)) => {
                return Err(WinError::Api {
                    op: "gio mount",
                    code: 0,
                    message: friendly_unmount_error(&stderr, "could not mount device"),
                });
            }
            Err(e) => {
                return Err(WinError::Api {
                    op: "gio mount",
                    code: 0,
                    message: e.to_string(),
                });
            }
        }
        if let Some(local) = crate::network::resolve_gvfs_local_path(uri) {
            return Ok(local);
        }
        let gio = query_gio_discovery();
        let gvfs_root = gvfs_root_dir();
        if let Some(found) = discover_gvfs_drives(&gvfs_root, &gio.mounts)
            .into_iter()
            .find(|d| d.mount_uri.as_deref() == Some(uri))
        {
            return Ok(found.root);
        }
        return Err(WinError::Api {
            op: "mount drive",
            code: 0,
            message: format!("mounted {uri}, but its local GVFS folder was not found"),
        });
    }

    Err(WinError::Invalid(
        "no device path or activation URI to mount".into(),
    ))
}

/// Checks whether `root` is still actively mounted (in `/proc/self/mountinfo` or inside `gvfs_root`).
fn is_mount_still_present(root: &Path, gvfs_root: &Path) -> bool {
    if root.starts_with(gvfs_root) && root != gvfs_root {
        return std::fs::symlink_metadata(root).is_ok();
    }
    read_mounts()
        .map(|all| all.iter().any(|m| m.mount_point == root))
        .unwrap_or(true)
}

/// Safely unmounts (and optionally powers off) a drive or GVFS mount on Linux.
/// When `force` is true, requests a lazy/force unmount (`udisksctl --force` / `gio mount -f`).
pub(crate) fn unmount_drive(
    root: &Path,
    mount_uri: Option<&str>,
    device: Option<&str>,
    eject: bool,
    force: bool,
) -> Result<UnmountOutcome> {
    // Refuse unmounting the mount holding $HOME.
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(all) = read_mounts()
        && let Some(home_m) = mount_for_path(&all, &home)
        && home_m.mount_point == root
    {
        return Err(WinError::Invalid(
            "cannot unmount the drive that holds your Home folder".into(),
        ));
    }

    // Look up device from mountinfo if caller did not pass it.
    let resolved_device = device.map(str::to_string).or_else(|| {
        read_mounts()
            .ok()
            .and_then(|all| {
                all.into_iter()
                    .find(|m| m.mount_point == root)
                    .map(|m| m.source)
            })
            .filter(|s| s.starts_with("/dev/"))
    });
    let whole_disk = resolved_device
        .as_deref()
        .map(|d| resolve_whole_disk_device(d, Path::new(SYS_CLASS_BLOCK)));
    let gvfs_root = gvfs_root_dir();

    let plan = build_unmount_plan_with_options(
        root,
        mount_uri,
        resolved_device.as_deref(),
        eject,
        force,
        Some(&gvfs_root),
        whole_disk.as_deref(),
    )
    .map_err(WinError::Invalid)?;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CmdFailKind {
        MissingOrUnsupported,
        Other,
    }

    let run_unmount = |cmd: &UnmountCommand| -> std::result::Result<(), (CmdFailKind, String)> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match run_cmd_timeout(&cmd.program, &args, UNMOUNT_TIMEOUT) {
            Ok((true, _, _)) => Ok(()),
            Ok((false, _, stderr)) => {
                let lower = stderr.to_ascii_lowercase();
                if lower.contains("not mounted") && !is_mount_still_present(root, &gvfs_root) {
                    return Ok(());
                }
                let kind = if lower.contains("not supported") || lower.contains("unsupported") {
                    CmdFailKind::MissingOrUnsupported
                } else {
                    CmdFailKind::Other
                };
                Err((kind, friendly_unmount_error(&stderr, "could not unmount")))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err((CmdFailKind::MissingOrUnsupported, e.to_string()))
            }
            Err(e) => Err((CmdFailKind::Other, e.to_string())),
        }
    };

    let run_power_off = |cmd: &UnmountCommand| -> bool {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        matches!(run_cmd_timeout(&cmd.program, &args, UNMOUNT_TIMEOUT), Ok((true, _, _)))
    };

    let mut used_eject_fallback = false;
    if let Err((fail_kind, primary_err)) = run_unmount(&plan.primary) {
        let allow_fallback = fail_kind == CmdFailKind::MissingOrUnsupported
            || (plan.primary.program == "gio" && plan.fallback.is_some());
        if allow_fallback && let Some(ref fb) = plan.fallback {
            if let Err((_, fb_err)) = run_unmount(fb) {
                let message = if fail_kind == CmdFailKind::MissingOrUnsupported {
                    fb_err
                } else {
                    primary_err
                };
                return Err(WinError::Api {
                    op: "unmount",
                    code: 0,
                    message,
                });
            }
            used_eject_fallback = eject && fb.args.iter().any(|a| a == "-e");
        } else {
            return Err(WinError::Api {
                op: "unmount",
                code: 0,
                message: primary_err,
            });
        }
    }

    if eject {
        if used_eject_fallback {
            return Ok(UnmountOutcome::Ejected);
        }
        if let Some(ref power_off) = plan.power_off {
            if run_power_off(power_off) {
                return Ok(UnmountOutcome::Ejected);
            }
            tracing::debug!(
                "power-off skipped/unsupported after unmount for {}",
                root.display()
            );
        } else if plan.primary.program == "gio" && plan.primary.args.iter().any(|a| a == "-e") {
            return Ok(UnmountOutcome::Ejected);
        }
    }

    Ok(UnmountOutcome::Unmounted)
}

/// Lists user-inspectable processes currently holding `root` open via `cwd`, `root`, `fd/*`,
/// or memory-mapped files in `/proc`.
pub(crate) fn find_mount_blockers(root: &Path) -> Vec<MountBlocker> {
    find_mount_blockers_in_proc(root, Path::new("/proc"), std::process::id())
}

fn match_under_mount<'a>(candidate: &'a str, roots: &[String]) -> Option<String> {
    let trimmed = candidate.strip_suffix(" (deleted)").unwrap_or(candidate);
    for r in roots {
        if trimmed == r {
            return Some(".".into());
        }
        if let Some(rest) = trimmed.strip_prefix(r.as_str())
            && let Some(rel) = rest.strip_prefix('/')
        {
            return Some(if rel.is_empty() {
                ".".into()
            } else {
                rel.to_string()
            });
        }
    }
    None
}

fn read_proc_name(pid_dir: &Path, pid: u32) -> String {
    if let Ok(comm) = std::fs::read_to_string(pid_dir.join("comm")) {
        let name = comm.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    if let Ok(cmdline) = std::fs::read(pid_dir.join("cmdline"))
        && let Some(first) = cmdline.split(|&b| b == 0).next()
        && !first.is_empty()
    {
        let s = String::from_utf8_lossy(first);
        if let Some(base) = Path::new(s.as_ref()).file_name().and_then(|n| n.to_str())
            && !base.is_empty()
        {
            return base.to_string();
        }
    }
    format!("PID {pid}")
}

/// Pure/testable `/proc` scanner for [`find_mount_blockers`].
pub(crate) fn find_mount_blockers_in_proc(
    root: &Path,
    proc_dir: &Path,
    self_pid: u32,
) -> Vec<MountBlocker> {
    const MAX_PATHS_PER_PROC: usize = 4;

    if !root.is_absolute() || root == Path::new("/") {
        return Vec::new();
    }

    let mut target_roots = Vec::new();
    let raw = root.to_string_lossy().trim_end_matches('/').to_string();
    if !raw.is_empty() {
        target_roots.push(raw);
    }
    if let Ok(canon) = std::fs::canonicalize(root) {
        let c = canon.to_string_lossy().trim_end_matches('/').to_string();
        if !c.is_empty() && !target_roots.contains(&c) {
            target_roots.push(c);
        }
    }
    if target_roots.is_empty() {
        return Vec::new();
    }

    let Ok(entries) = std::fs::read_dir(proc_dir) else {
        return Vec::new();
    };

    let mut blockers = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid) = fname.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let pid_dir = entry.path();
        let mut found_paths: Vec<String> = Vec::new();
        fn push_path(found_paths: &mut Vec<String>, label: String) {
            if found_paths.len() < MAX_PATHS_PER_PROC && !found_paths.contains(&label) {
                found_paths.push(label);
            }
        }

        if let Ok(cwd) = std::fs::read_link(pid_dir.join("cwd")) {
            let s = cwd.to_string_lossy();
            if let Some(rel) = match_under_mount(&s, &target_roots) {
                let label = if rel == "." {
                    "working folder (root)".into()
                } else {
                    format!("working folder: {rel}")
                };
                push_path(&mut found_paths, label);
            }
        }
        if let Ok(proot) = std::fs::read_link(pid_dir.join("root")) {
            let s = proot.to_string_lossy();
            if let Some(rel) = match_under_mount(&s, &target_roots) {
                push_path(&mut found_paths, format!("chroot: {rel}"));
            }
        }
        if let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) {
            for fd in fds.flatten() {
                if found_paths.len() >= MAX_PATHS_PER_PROC {
                    break;
                }
                if let Ok(target) = std::fs::read_link(fd.path()) {
                    let s = target.to_string_lossy();
                    if let Some(rel) = match_under_mount(&s, &target_roots) {
                        push_path(&mut found_paths, rel);
                    }
                }
            }
        }
        if found_paths.len() < MAX_PATHS_PER_PROC
            && let Ok(maps) = std::fs::read_to_string(pid_dir.join("maps"))
        {
            for line in maps.lines() {
                if found_paths.len() >= MAX_PATHS_PER_PROC {
                    break;
                }
                if let Some(idx) = line.find('/') {
                    let path_part = line[idx..].trim();
                    if let Some(rel) = match_under_mount(path_part, &target_roots) {
                        push_path(&mut found_paths, rel);
                    }
                }
            }
        }

        if !found_paths.is_empty() {
            blockers.push(MountBlocker {
                pid,
                name: read_proc_name(&pid_dir, pid),
                paths: found_paths,
                is_self: pid == self_pid,
            });
        }
    }

    blockers.sort_by(|a, b| {
        a.is_self
            .cmp(&b.is_self)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    blockers
}

fn pid_is_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Sends `SIGTERM` to user-owned blocking PIDs, waits briefly for exit, and optionally
/// escalates survivors to `SIGKILL` when `force_kill` is true.
pub(crate) fn close_mount_blockers(pids: &[u32], force_kill: bool) -> CloseBlockersReport {
    let self_pid = std::process::id();
    let mut report = CloseBlockersReport::default();
    let mut seen = HashSet::new();
    let mut signaled: Vec<u32> = Vec::new();

    for &pid in pids {
        if !seen.insert(pid) {
            continue;
        }
        if pid <= 1 || pid == self_pid {
            report.skipped.push(pid);
            continue;
        }
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            report.skipped.push(pid);
            continue;
        };
        // SAFETY: validated positive pid != 1 and != self_pid.
        let rc = unsafe { libc::kill(raw, libc::SIGTERM) };
        if rc == 0 {
            signaled.push(pid);
        } else {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => report.closed.push(pid),
                _ => report.skipped.push(pid),
            }
        }
    }

    fn wait_until_gone(pending: &mut Vec<u32>, closed: &mut Vec<u32>, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        while !pending.is_empty() && Instant::now() < deadline {
            pending.retain(|&pid| {
                if pid_is_alive(pid) {
                    true
                } else {
                    closed.push(pid);
                    false
                }
            });
            if !pending.is_empty() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    wait_until_gone(&mut signaled, &mut report.closed, Duration::from_millis(1500));

    if force_kill && !signaled.is_empty() {
        let mut kill_pending = Vec::new();
        for pid in signaled.drain(..) {
            if let Ok(raw) = libc::pid_t::try_from(pid) {
                // SAFETY: already validated pid > 1 && pid != self_pid.
                let rc = unsafe { libc::kill(raw, libc::SIGKILL) };
                if rc == 0 {
                    kill_pending.push(pid);
                } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    report.closed.push(pid);
                } else {
                    report.still_running.push(pid);
                }
            }
        }
        wait_until_gone(&mut kill_pending, &mut report.closed, Duration::from_millis(500));
        report.still_running.extend(kill_pending);
    } else {
        report.still_running.extend(signaled);
    }

    report
}

/// True if the volume that holds `path` is a removable device (see [`kind_of`]).
pub(crate) fn path_is_removable(path: &Path) -> io::Result<bool> {
    let mounts = read_mounts()?;
    let abs = std::path::absolute(path)?;
    Ok(mount_for_path(&mounts, &abs)
        .is_some_and(|m| kind_of(m, Path::new(SYS_DEV_BLOCK)) == DriveKind::Removable))
}

/// `//host/share` (lowercased) if `path` lies on a CIFS/SMB mount, else `None`.
pub(crate) fn network_share_of(path: &Path) -> io::Result<Option<String>> {
    let mounts = read_mounts()?;
    let abs = std::path::absolute(path)?;
    Ok(mount_for_path(&mounts, &abs)
        .filter(|m| matches!(m.fs_type.as_str(), "cifs" | "smb3"))
        .map(|m| m.source.to_lowercase()))
}

/// The volume that holds `path`: `uuid:<UUID>` from `/dev/disk/by-uuid` when the device has
/// one, else `dev:<major>:<minor>` of its mount.
pub(crate) fn volume_identity(path: &Path) -> io::Result<String> {
    let mounts = read_mounts()?;
    let abs = std::path::absolute(path)?;
    let m = mount_for_path(&mounts, &abs)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no mount holds the path"))?;
    if let Some(uuid) = udev_name_of(&udev_links(BY_UUID), &m.source) {
        return Ok(format!("uuid:{uuid}"));
    }
    Ok(format!("dev:{}:{}", m.major, m.minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A realistic `/proc/self/mountinfo` from an Ubuntu btrfs install with extra disks.
    const SAMPLE: &str = "\
20 1 0:19 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
21 1 0:20 / /sys rw,nosuid,nodev,noexec,relatime shared:7 - sysfs sysfs rw
22 1 0:5 / /dev rw,nosuid,relatime shared:2 - devtmpfs udev rw,size=8021276k,mode=755
23 22 0:6 / /dev/pts rw,nosuid,noexec,relatime shared:3 - devpts devpts rw,gid=5,mode=620
24 1 0:23 / /run rw,nosuid,nodev,noexec,relatime shared:24 - tmpfs tmpfs rw,size=1621692k,mode=755
25 1 8:2 /@ / rw,relatime,discard=async,subvolid=256,subvol=/@ shared:1 - btrfs /dev/sda2 rw,subvolid=256,subvol=/@
26 25 8:2 /@home /home rw,relatime,subvolid=257,subvol=/@home shared:2 - btrfs /dev/sda2 rw,subvolid=257,subvol=/@home
27 25 8:1 / /boot/efi rw,relatime shared:28 - vfat /dev/sda1 rw,fmask=0077,dmask=0077,codepage=437
28 25 8:2 /@snap /snap rw,relatime,subvolid=258,subvol=/@snap shared:29 - btrfs /dev/sda2 rw,subvolid=258,subvol=/@snap
29 25 7:0 / /snap/core22/1722 ro,nodev,relatime shared:30 - squashfs /dev/loop0 ro,errors=continue
30 25 0:31 / /run/snapd/ns rw,nosuid,nodev,noexec,relatime shared:31 - nsfs nsfs rw
31 25 0:52 / /run/user/1000/doc rw,nosuid,nodev,relatime - fuse.portal portal rw,user_id=1000
32 25 0:33 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:9 - cgroup2 cgroup2 rw,nsdelegate
33 25 8:17 / /mnt/data rw,relatime shared:40 - xfs /dev/sdb1 rw,attr2,inode64
34 33 8:17 /backups /mnt/bind rw,relatime shared:40 - xfs /dev/sdb1 rw,attr2,inode64
35 25 8:33 / /run/media/zuhu/My\\040Disk rw,nosuid,nodev,relatime shared:41 - exfat /dev/sdc1 rw,uid=1000,gid=1000
36 25 8:34 / /media/zuhu/Ubuntu\\04022.04 ro,nosuid,nodev,relatime - iso9660 /dev/sr0 ro,iocharset=utf8
37 25 0:60 / /mnt/nas rw,relatime - nfs4 nas:/export rw,vers=4.2,proto=tcp
38 25 0:61 / /mnt/share rw,relatime - cifs //nas/Media rw,vers=3.1.1,uid=1000
39 25 0:62 / /home/zuhu/Remote rw,nosuid,nodev,relatime - fuse.sshfs user@box:/srv rw,user_id=1000
40 25 0:70 / /run/user/1000/gvfs rw,nosuid,nodev,relatime - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000
41 25 0:71 / /var/snap/x/y rw,relatime - ext4 /dev/sdd2 rw
42 25 0:72 / /mnt/with\\040tab\\011x rw,relatime - ext4 /dev/sdd3 rw
";

    fn visible_points(home: Option<&str>) -> Vec<String> {
        let all = parse_mountinfo(SAMPLE);
        visible_mounts(&all, home.map(Path::new))
            .into_iter()
            .map(|m| m.mount_point.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn mountinfo_parses_every_line_with_decoded_escapes() {
        let all = parse_mountinfo(SAMPLE);
        assert_eq!(all.len(), 23);
        let disk = all.iter().find(|m| m.fs_type == "exfat").unwrap();
        assert_eq!(disk.mount_point, PathBuf::from("/run/media/zuhu/My Disk"));
        assert_eq!((disk.major, disk.minor), (8, 33));
        assert_eq!(disk.source, "/dev/sdc1");
        let tab = all
            .iter()
            .find(|m| m.fs_type == "ext4" && m.source == "/dev/sdd3")
            .unwrap();
        assert_eq!(tab.mount_point, PathBuf::from("/mnt/with tab\tx"));
        let share = all.iter().find(|m| m.fs_type == "cifs").unwrap();
        assert_eq!(share.source, "//nas/Media");
    }

    #[test]
    fn unescape_decodes_octal_escapes_only() {
        assert_eq!(unescape(r"a\040b\011c\134d"), "a b\tc\\d");
        // Non-UTF-8 bytes (raw and escaped) are kept as they are.
        assert_eq!(unescape(b"caf\xe9\\040x").as_bytes(), b"caf\xe9 x");
        assert_eq!(unescape(r"no\escape\04"), r"no\escape\04");
        assert_eq!(
            unescape(r"\777"),
            r"\777",
            "values above 255 are kept literally"
        );
    }

    #[test]
    fn udev_names_decode_hex_escapes() {
        assert_eq!(decode_udev_name(r"My\x20Disk"), "My Disk");
        assert_eq!(decode_udev_name(r"Data\x2d1"), "Data-1");
        assert_eq!(decode_udev_name(r"plain"), "plain");
        assert_eq!(decode_udev_name(r"bad\xZZ"), r"bad\xZZ");
    }

    #[test]
    fn label_fallback_uses_mount_name_or_file_system() {
        assert_eq!(label_fallback(Path::new("/")), "File System");
        assert_eq!(label_fallback(Path::new("/mnt/data")), "data");
        assert_eq!(
            label_fallback(Path::new("/run/media/zuhu/My Disk")),
            "My Disk"
        );
    }

    #[test]
    fn visible_mounts_keeps_user_file_systems_only() {
        let got = visible_points(Some("/home/zuhu"));
        assert_eq!(
            got,
            [
                "/",
                "/home",
                "/mnt/data",
                "/run/media/zuhu/My Disk",
                "/media/zuhu/Ubuntu 22.04",
                "/mnt/nas",
                "/mnt/share",
                "/home/zuhu/Remote",
                "/mnt/with tab\tx",
            ]
        );
    }

    #[test]
    fn visible_mounts_drops_bind_mount_of_the_same_device() {
        let got = visible_points(None);
        assert!(got.contains(&"/mnt/data".to_string()));
        assert!(!got.contains(&"/mnt/bind".to_string()));
    }

    #[test]
    fn visible_mounts_excludes_system_and_pseudo_mounts() {
        let got = visible_points(Some("/home/zuhu"));
        for bad in [
            "/boot/efi",
            "/snap/core22/1722",
            "/var/snap/x/y",
            "/run/user/1000/gvfs",
            "/proc",
            "/sys/fs/cgroup",
        ] {
            assert!(!got.iter().any(|p| p == bad), "{bad} listed");
        }
    }

    #[test]
    fn home_mount_is_listed_even_without_root_match() {
        // Home on its own disk, mounted under a path the system filter would hide.
        let text =
            "1 0 8:2 / / rw - ext4 /dev/sda2 rw\n2 1 8:9 / /run/home rw - ext4 /dev/sdb1 rw\n";
        let all = parse_mountinfo(text);
        let got: Vec<String> = visible_mounts(&all, Some(Path::new("/run/home/zuhu")))
            .into_iter()
            .map(|m| m.mount_point.to_string_lossy().into_owned())
            .collect();
        assert_eq!(got, ["/", "/run/home"]);
    }

    #[test]
    fn mount_for_path_takes_the_longest_mount_point() {
        let all = parse_mountinfo(SAMPLE);
        let at = |p: &str| mount_for_path(&all, Path::new(p)).map(|m| m.mount_point.clone());
        assert_eq!(at("/home/zuhu/doc.txt"), Some(PathBuf::from("/home")));
        assert_eq!(at("/mnt/data/x/y"), Some(PathBuf::from("/mnt/data")));
        assert_eq!(at("/etc/hosts"), Some(PathBuf::from("/")));
    }

    #[test]
    fn makedev_matches_glibc_encoding() {
        assert_eq!(makedev(8, 2), 0x802);
        // Minor bits above 0xff move to bit 20 and up.
        assert_eq!(makedev(8, 0x101), 0x10_0801);
        // Folding xors the high word into the low one.
        assert_eq!(fold_dev(0x1_0000_0802), 0x803);
    }

    fn fake_sysfs() -> tempfile::TempDir {
        // devices/disk (removable flag), devices/disk/part (a partition), and the
        // dev/MAJ:MIN links that sysfs keeps under /sys/dev/block.
        let root = tempfile::tempdir().unwrap();
        let disk = root.path().join("devices/disk");
        let part = disk.join("part");
        std::fs::create_dir_all(&part).unwrap();
        std::fs::write(disk.join("removable"), "1\n").unwrap();
        std::fs::write(part.join("partition"), "1\n").unwrap();
        let dev = root.path().join("dev");
        std::fs::create_dir_all(&dev).unwrap();
        std::os::unix::fs::symlink("../devices/disk", dev.join("8:0")).unwrap();
        std::os::unix::fs::symlink("../devices/disk/part", dev.join("8:1")).unwrap();
        root
    }

    #[test]
    fn removable_flag_is_read_for_disks_and_their_partitions() {
        let root = fake_sysfs();
        let dev = root.path().join("dev");
        assert!(device_is_removable(&dev, 8, 0), "whole removable disk");
        assert!(
            device_is_removable(&dev, 8, 1),
            "partition takes its disk's flag"
        );
        assert!(!device_is_removable(&dev, 8, 7), "no such device");
    }

    #[test]
    fn fixed_disk_is_not_removable() {
        let root = fake_sysfs();
        std::fs::write(root.path().join("devices/disk/removable"), "0\n").unwrap();
        assert!(!device_is_removable(&root.path().join("dev"), 8, 0));
        assert!(!device_is_removable(&root.path().join("dev"), 8, 1));
    }

    #[test]
    fn kinds_follow_fs_type_and_sysfs() {
        let root = fake_sysfs();
        let dev = root.path().join("dev");
        let m = |fs: &str, src: &str, major, minor| Mount {
            mount_point: PathBuf::from("/x"),
            major,
            minor,
            fs_type: fs.into(),
            source: src.into(),
        };
        assert_eq!(
            kind_of(&m("nfs4", "nas:/e", 0, 45), &dev),
            DriveKind::Network
        );
        assert_eq!(
            kind_of(&m("cifs", "//nas/m", 0, 46), &dev),
            DriveKind::Network
        );
        assert_eq!(
            kind_of(&m("iso9660", "/dev/sr0", 11, 0), &dev),
            DriveKind::CdRom
        );
        assert_eq!(
            kind_of(&m("iso9660", "/dev/loop3", 7, 3), &dev),
            DriveKind::Fixed
        );
        assert_eq!(
            kind_of(&m("vfat", "/dev/sdb1", 8, 1), &dev),
            DriveKind::Removable
        );
        assert_eq!(
            kind_of(&m("ext4", "/dev/sdz9", 8, 9), &dev),
            DriveKind::Fixed
        );
    }

    #[test]
    fn statvfs_reports_the_root_file_system() {
        let (total, free) = statvfs_space(Path::new("/")).unwrap();
        assert!(total > 0);
        assert!(free <= total);
    }

    #[test]
    fn statvfs_of_missing_path_is_an_error() {
        assert!(statvfs_space(Path::new("/no/such/forge/path")).is_err());
    }

    #[test]
    fn path_lookup_does_not_need_the_path_to_exist() {
        // Lexical match: a missing path still resolves to its mount.
        let all = parse_mountinfo(SAMPLE);
        assert!(mount_for_path(&all, Path::new("/mnt/data/not/there")).is_some());
    }
    #[test]
    fn a_mount_with_a_query_in_flight_gets_no_second_one() {
        let p = Path::new("/zxraw-test/in-flight-mount");
        let first = InFlight::claim(p).expect("first claim");
        assert!(InFlight::claim(p).is_none(), "a second query must wait");
        assert!(InFlight::claim(Path::new("/zxraw-test/other")).is_some());
        drop(first);
        assert!(
            InFlight::claim(p).is_some(),
            "free again once the query returned"
        );
    }

    #[test]
    fn non_utf8_mount_points_are_kept_byte_for_byte() {
        let mut line = b"36 25 8:33 / /media/caf".to_vec();
        line.extend_from_slice(b"\xe9\\040disk rw,nosuid shared:1 - vfat /dev/sdc1 rw\n");
        let all = parse_mountinfo(&line);
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].mount_point.as_os_str().as_bytes(),
            b"/media/caf\xe9 disk"
        );
    }

    #[test]
    fn gio_mount_li_parses_usb_mtp_smb_and_sftp_mounts() {
        let sample = "\
Drive(0): SanDisk Ultra USB 3.0
  Type: GProxyDrive (GProxyVolumeMonitorUDisks2)
  is_removable=1
  is_media_removable=1
  can_eject=1
  Volume(0): PHOTOS_USB
    Type: GProxyVolume (GProxyVolumeMonitorUDisks2)
    ids:
      unix-device: '/dev/sdb1'
    Mount(0): PHOTOS_USB -> file:///run/media/zuhu/PHOTOS%20USB
      Type: GProxyMount (GProxyVolumeMonitorUDisks2)
      default_location=file:///run/media/zuhu/PHOTOS%20USB
      can_unmount=1
      can_eject=1
Volume(0): Pixel 7
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  activation_root=mtp://Google_Pixel_7_1234/
  Mount(0): Pixel 7 -> mtp://Google_Pixel_7_1234/
    Type: GProxyMount (GProxyVolumeMonitorMTP)
    can_unmount=1
    can_eject=0
Mount(1): photos on nas -> smb://nas.local/photos/
  Type: GDaemonMount
  default_location=smb://nas.local/photos/
  can_unmount=1
  can_eject=0
Mount(2): dev on box -> sftp://dev@box.example.com/srv/
  Type: GDaemonMount
  default_location=sftp://dev@box.example.com/srv/
  can_unmount=1
  can_eject=0
";
        let mounts = parse_gio_mount_li(sample);
        assert_eq!(mounts.len(), 4, "{mounts:?}");

        assert_eq!(mounts[0].name, "PHOTOS_USB");
        assert_eq!(mounts[0].uri, "file:///run/media/zuhu/PHOTOS%20USB");
        assert_eq!(mounts[0].unix_device.as_deref(), Some("/dev/sdb1"));
        assert!(mounts[0].is_removable);
        assert!(mounts[0].can_unmount);
        assert!(mounts[0].can_eject);
        assert_eq!(
            file_uri_to_path(&mounts[0].uri),
            Some(PathBuf::from("/run/media/zuhu/PHOTOS USB"))
        );

        assert_eq!(mounts[1].name, "Pixel 7");
        assert_eq!(mounts[1].uri, "mtp://Google_Pixel_7_1234/");
        assert!(mounts[1].can_unmount);
        assert!(!mounts[1].can_eject);

        assert_eq!(mounts[2].name, "photos on nas");
        assert_eq!(mounts[2].uri, "smb://nas.local/photos/");
        assert!(mounts[2].can_unmount);

        assert_eq!(mounts[3].name, "dev on box");
        assert_eq!(mounts[3].uri, "sftp://dev@box.example.com/srv/");
        assert!(mounts[3].can_unmount);
    }

    #[test]
    fn gvfs_dir_names_parse_smb_sftp_ftp_mtp_and_dav() {
        let smb = parse_gvfs_dir_name("smb-share:server=nas.local,share=My%20Photos").unwrap();
        assert_eq!(smb.kind, DriveKind::Network);
        assert_eq!(smb.label, "My Photos on nas.local");
        assert_eq!(smb.uri, "smb://nas.local/My%20Photos");

        let sftp = parse_gvfs_dir_name("sftp:host=box.example.com,user=dev,port=2222").unwrap();
        assert_eq!(sftp.kind, DriveKind::Network);
        assert_eq!(sftp.label, "dev@box.example.com (SFTP)");
        assert_eq!(sftp.uri, "sftp://dev@box.example.com:2222/");

        let ftp = parse_gvfs_dir_name("ftp:host=files.example.org").unwrap();
        assert_eq!(ftp.kind, DriveKind::Network);
        assert_eq!(ftp.label, "files.example.org (FTP)");

        let mtp = parse_gvfs_dir_name("mtp:host=Google_Pixel_7_1234").unwrap();
        assert_eq!(mtp.kind, DriveKind::Removable);
        assert_eq!(mtp.label, "Google Pixel 7 1234");

        let dav = parse_gvfs_dir_name("dav:host=cloud.example.com,ssl=true,prefix=%2Fdav%20dir").unwrap();
        assert_eq!(dav.kind, DriveKind::Network);
        assert_eq!(dav.uri, "davs://cloud.example.com/dav%20dir");

        assert!(parse_gvfs_dir_name("not-a-gvfs-entry").is_none());
    }

    #[test]
    fn gio_matches_handles_ipv6_and_mtp_boundaries() {
        let ipv6_dir = parse_gvfs_dir_name("sftp:host=[fe80::1],user=dev,port=2222").unwrap();
        let gio_ipv6 = GioMount {
            name: "IPv6 Box".into(),
            uri: "sftp://dev@[fe80::1]:2222/".into(),
            default_location: None,
            unix_device: None,
            can_unmount: true,
            can_eject: false,
            is_removable: false,
        };
        assert!(gio_matches_gvfs_dir(&gio_ipv6, &ipv6_dir));

        let mtp1 = parse_gvfs_dir_name("mtp:host=Phone_1").unwrap();
        let gio_mtp10 = GioMount {
            name: "Phone 10".into(),
            uri: "mtp://Phone_10/".into(),
            default_location: None,
            unix_device: None,
            can_unmount: true,
            can_eject: false,
            is_removable: true,
        };
        assert!(!gio_matches_gvfs_dir(&gio_mtp10, &mtp1));
    }

    #[test]
    fn run_cmd_timeout_handles_non_utf8_stdout_lossily() {
        let (ok, stdout, _) =
            run_cmd_timeout("printf", &["a\\xffb"], Duration::from_secs(2)).unwrap();
        assert!(ok);
        assert!(stdout.starts_with('a') && stdout.ends_with('b'), "{stdout:?}");
    }

    #[test]
    fn discover_gvfs_drives_enriches_fuse_dirs_with_gio_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("smb-share:server=nas.local,share=photos")).unwrap();
        std::fs::create_dir(dir.path().join("mtp:host=Google_Pixel_7_1234")).unwrap();
        std::fs::create_dir(dir.path().join("sftp:host=box.example.com,user=dev")).unwrap();
        std::fs::create_dir(dir.path().join(".hidden")).unwrap();

        let gio = vec![
            GioMount {
                name: "Studio Photos".into(),
                uri: "smb://nas.local/photos/".into(),
                default_location: Some("smb://nas.local/photos/".into()),
                unix_device: None,
                can_unmount: true,
                can_eject: false,
                is_removable: false,
            },
            GioMount {
                name: "Pixel 7".into(),
                uri: "mtp://Google_Pixel_7_1234/".into(),
                default_location: None,
                unix_device: None,
                can_unmount: true,
                can_eject: false,
                is_removable: true,
            },
        ];

        let drives = discover_gvfs_drives(dir.path(), &gio);
        assert_eq!(drives.len(), 3, "{drives:?}");

        let mtp = drives.iter().find(|d| d.fs_name == "gvfs-mtp").unwrap();
        assert_eq!(mtp.label, "Pixel 7");
        assert_eq!(mtp.kind, DriveKind::Removable);
        assert_eq!(mtp.mount_uri.as_deref(), Some("mtp://Google_Pixel_7_1234/"));
        assert!(mtp.can_unmount);

        let smb = drives.iter().find(|d| d.fs_name == "gvfs-smb").unwrap();
        assert_eq!(smb.label, "Studio Photos");
        assert_eq!(smb.kind, DriveKind::Network);

        let sftp = drives.iter().find(|d| d.fs_name == "gvfs-sftp").unwrap();
        assert_eq!(sftp.label, "dev@box.example.com (SFTP)");
        assert_eq!(sftp.kind, DriveKind::Network);
    }

    #[test]
    fn unmount_plan_builds_safe_arg_vectors_for_usb_gvfs_and_rejects_root() {
        let gvfs = Path::new("/run/user/1000/gvfs");
        assert!(build_unmount_plan(Path::new("/"), None, None, false, Some(gvfs), None).is_err());
        assert!(
            build_unmount_plan(Path::new("relative"), None, None, false, Some(gvfs), None).is_err()
        );

        // Removable USB drive with eject -> udisksctl unmount + power-off whole disk + gio fallback.
        let usb = build_unmount_plan(
            Path::new("/run/media/zuhu/CARD"),
            None,
            Some("/dev/sdb1"),
            true,
            Some(gvfs),
            Some("/dev/sdb"),
        )
        .unwrap();
        assert_eq!(usb.primary.program, "udisksctl");
        assert_eq!(
            usb.primary.args,
            ["unmount", "--no-user-interaction", "-b", "/dev/sdb1"]
        );
        assert_eq!(
            usb.power_off.as_ref().unwrap().args,
            ["power-off", "--no-user-interaction", "-b", "/dev/sdb"]
        );
        assert_eq!(
            usb.fallback.as_ref().unwrap().args,
            ["mount", "-e", "--", "/run/media/zuhu/CARD"]
        );

        // GVFS SFTP share -> gio mount -u -- sftp://...
        let sftp = build_unmount_plan(
            Path::new("/run/user/1000/gvfs/sftp:host=box,user=dev"),
            Some("sftp://dev@box/"),
            None,
            false,
            Some(gvfs),
            None,
        )
        .unwrap();
        assert_eq!(sftp.primary.program, "gio");
        assert_eq!(sftp.primary.args, ["mount", "-u", "--", "sftp://dev@box/"]);
        assert!(sftp.power_off.is_none());
        assert_eq!(
            sftp.fallback.as_ref().unwrap().args,
            ["mount", "-u", "--", "/run/user/1000/gvfs/sftp:host=box,user=dev"]
        );
    }

    #[test]
    fn resolve_whole_disk_device_finds_parent_disk_from_sysfs() {
        let root = fake_sysfs();
        // fake_sysfs has devices/disk and devices/disk/part; create sys/class/block links.
        let class_block = root.path().join("class_block");
        std::fs::create_dir_all(&class_block).unwrap();
        std::os::unix::fs::symlink("../devices/disk/part", class_block.join("sdb1")).unwrap();
        std::os::unix::fs::symlink("../devices/disk", class_block.join("sdb")).unwrap();

        assert_eq!(
            resolve_whole_disk_device("/dev/sdb1", &class_block),
            "/dev/disk"
        );
        assert_eq!(
            resolve_whole_disk_device("/dev/sdb", &class_block),
            "/dev/sdb"
        );
        assert_eq!(
            resolve_whole_disk_device("//nas/share", &class_block),
            "//nas/share"
        );
    }

    #[test]
    fn friendly_unmount_error_recognises_busy_and_permission_errors() {
        assert!(
            friendly_unmount_error("Error unmounting /dev/sdb1: target is busy", "err")
                .contains("in use")
        );
        assert!(
            friendly_unmount_error("Not authorized to perform operation", "err")
                .contains("Permission denied")
        );
    }

    #[test]
    fn unmounted_removable_volumes_and_udisksctl_output_are_parsed() {
        let sample = "\
Drive(0): Generic USB Flash Disk
  Type: GProxyDrive (GProxyVolumeMonitorUDisks2)
  is_removable=1
  can_eject=1
  Volume(0): CAMERA_SD
    Type: GProxyVolume (GProxyVolumeMonitorUDisks2)
    ids:
      unix-device: '/dev/sdc1'
    can_mount=1
    can_eject=1
Volume(0): Pixel 8
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  activation_root=mtp://Google_Pixel_8/
  can_mount=1
";
        let disc = parse_gio_mount_li_full(sample);
        assert!(disc.mounts.is_empty());
        assert_eq!(disc.unmounted_volumes.len(), 2, "{disc:?}");
        assert_eq!(disc.unmounted_volumes[0].name, "CAMERA_SD");
        assert_eq!(
            disc.unmounted_volumes[0].unix_device.as_deref(),
            Some("/dev/sdc1")
        );
        assert!(disc.unmounted_volumes[0].can_eject);
        assert_eq!(disc.unmounted_volumes[1].name, "Pixel 8");
        assert_eq!(
            disc.unmounted_volumes[1].activation_root.as_deref(),
            Some("mtp://Google_Pixel_8/")
        );

        assert_eq!(
            parse_udisksctl_mount_output("Mounted /dev/sdc1 at /run/media/zuhu/CAMERA SD.\n"),
            Some(PathBuf::from("/run/media/zuhu/CAMERA SD"))
        );
        assert_eq!(
            parse_udisksctl_mount_output("Mounted /dev/sdc1 at /run/media/zuhu/dir..\n"),
            Some(PathBuf::from("/run/media/zuhu/dir."))
        );
        assert_eq!(parse_udisksctl_mount_output("Error mounting"), None);
    }

    #[test]
    fn force_unmount_plan_adds_force_flags() {
        let gvfs = Path::new("/run/user/1000/gvfs");
        let usb = build_unmount_plan_with_options(
            Path::new("/run/media/zuhu/CARD"),
            None,
            Some("/dev/sdb1"),
            true,
            true,
            Some(gvfs),
            Some("/dev/sdb"),
        )
        .unwrap();
        assert_eq!(
            usb.primary.args,
            ["unmount", "--force", "--no-user-interaction", "-b", "/dev/sdb1"]
        );
        assert_eq!(
            usb.fallback.as_ref().unwrap().args,
            ["mount", "-e", "-f", "--", "/run/media/zuhu/CARD"]
        );

        let smb = build_unmount_plan_with_options(
            Path::new("/run/user/1000/gvfs/smb-share:server=nas,share=data"),
            Some("smb://nas/data"),
            None,
            false,
            true,
            Some(gvfs),
            None,
        )
        .unwrap();
        assert_eq!(
            smb.primary.args,
            ["mount", "-u", "-f", "--", "smb://nas/data"]
        );
    }

    #[test]
    fn find_mount_blockers_scans_cwd_fds_and_maps_without_prefix_false_positives() {
        let tmp = tempfile::tempdir().unwrap();
        let proc_dir = tmp.path().join("proc");
        let mount = tmp.path().join("mnt").join("MSI DATAMAG");
        let sibling = tmp.path().join("mnt").join("MSI DATAMAG2");
        std::fs::create_dir_all(mount.join("photos")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        // PID 101: cwd inside mount + open file inside mount.
        let p101 = proc_dir.join("101");
        std::fs::create_dir_all(p101.join("fd")).unwrap();
        std::fs::write(p101.join("comm"), "antigravity\n").unwrap();
        std::os::unix::fs::symlink(mount.join("photos"), p101.join("cwd")).unwrap();
        std::os::unix::fs::symlink(mount.join("photos/a.raw"), p101.join("fd/3")).unwrap();

        // PID 202: sibling mount with matching string prefix -> must NOT match.
        let p202 = proc_dir.join("202");
        std::fs::create_dir_all(p202.join("fd")).unwrap();
        std::fs::write(p202.join("comm"), "other\n").unwrap();
        std::os::unix::fs::symlink(&sibling, p202.join("cwd")).unwrap();

        // PID 303 (self): memory-mapped file on mount.
        let p303 = proc_dir.join("303");
        std::fs::create_dir_all(&p303).unwrap();
        std::fs::write(p303.join("comm"), "zxraw\n").unwrap();
        std::fs::write(
            p303.join("maps"),
            format!(
                "7f000000-7f001000 r--p 00000000 08:01 123 {}/clip.mp4 (deleted)\n",
                mount.display()
            ),
        )
        .unwrap();

        let blockers = find_mount_blockers_in_proc(&mount, &proc_dir, 303);
        assert_eq!(blockers.len(), 2, "{blockers:?}");
        assert_eq!(blockers[0].pid, 101);
        assert_eq!(blockers[0].name, "antigravity");
        assert!(!blockers[0].is_self);
        assert!(blockers[0].paths.contains(&"working folder: photos".to_string()));
        assert!(blockers[0].paths.contains(&"photos/a.raw".to_string()));

        assert_eq!(blockers[1].pid, 303);
        assert!(blockers[1].is_self);
        assert_eq!(blockers[1].paths, vec!["clip.mp4".to_string()]);
    }

    #[test]
    fn close_mount_blockers_refuses_init_and_self_pids() {
        let self_pid = std::process::id();
        let report = close_mount_blockers(&[0, 1, self_pid], false);
        assert_eq!(report.skipped, vec![0, 1, self_pid]);
        assert!(report.closed.is_empty());
        assert!(report.still_running.is_empty());
    }
}
