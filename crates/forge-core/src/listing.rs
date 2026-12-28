//! Directory enumeration.
//!
//! On Windows `std::fs::read_dir` is backed by `FindFirstFileExW`, and
//! `DirEntry::metadata()` returns the data already captured by the find call — no
//! extra syscall per entry. That makes a plain `read_dir` loop fast enough for folders
//! with tens of thousands of items, provided it runs off the UI thread and streams
//! results in batches (see [`list_dir_streaming`]).

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use forge_jobs::CancelToken;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::model::{EntryKind, FileEntry, ext_of_name};

/// Build a [`FileEntry`] from a path using `symlink_metadata` (does not follow links).
pub fn entry_for_path(path: &Path) -> Result<FileEntry> {
    let md = fs::symlink_metadata(path).map_err(|e| CoreError::io(path, e))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    Ok(entry_from_metadata(path.to_path_buf(), name, &md))
}

/// The size of a listed file, correcting the one case where the listing is wrong.
///
/// NTFS updates the size kept in a file's directory entry (what `FindFirstFileExW`, and so
/// `read_dir`, returns) only when a handle to the file is closed. A file still being written
/// (a recording, a download, a copy in progress) is therefore listed as 0 bytes, however big
/// it already is. For those, the size is read from the file itself through a handle opened
/// for attributes only, which never downloads a cloud placeholder. Online-only placeholders
/// carry their real size in the listing, and network paths are not touched (a round trip per
/// file), so both keep the listed size.
pub fn live_file_size(path: &Path, listed: u64, online_only: bool, network: bool) -> u64 {
    if listed != 0 || online_only || network {
        return listed;
    }
    fs::symlink_metadata(path)
        .ok()
        .filter(|md| md.is_file())
        .map_or(listed, |md| md.len())
}

/// An entry from metadata read by path (`symlink_metadata` opens the file, so its size is
/// already live and nothing more is read).
fn entry_from_metadata(path: std::path::PathBuf, name: String, md: &fs::Metadata) -> FileEntry {
    entry_from_listed_metadata(path, name, md, false)
}

/// Like [`entry_from_metadata`] for an entry of a directory listing, whose size may be stale
/// (see [`live_file_size`]). `correct_size`: the listing runs on a background thread over a
/// local folder, so a 0-byte file may be opened to read its live size.
fn entry_from_listed_metadata(
    path: std::path::PathBuf,
    name: String,
    md: &fs::Metadata,
    correct_size: bool,
) -> FileEntry {
    let ft = md.file_type();
    // On Windows `is_symlink` is true for name-surrogate reparse points: symlinks and
    // junctions. Cloud placeholders (OneDrive files-on-demand) are reparse points too but are
    // ordinary files/folders to the user, so the raw reparse attribute is not used here.
    let kind = if ft.is_symlink() {
        EntryKind::Link
    } else if ft.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    let (hidden, system) = hidden_system(&name, md);
    let ext = if kind == EntryKind::Dir {
        String::new()
    } else {
        ext_of_name(&name)
    };
    let online_only = crate::cloud::is_online_only_metadata(&path, md);
    let size = if kind == EntryKind::File {
        #[cfg(windows)]
        {
            if correct_size {
                live_file_size(&path, md.len(), online_only, false)
            } else {
                md.len()
            }
        }
        #[cfg(not(windows))]
        {
            let _ = correct_size;
            md.len()
        }
    } else {
        0
    };
    FileEntry {
        name,
        kind,
        size,
        modified: md.modified().ok(),
        created: md.created().ok(),
        hidden,
        system,
        readonly: md.permissions().readonly(),
        online_only,
        ext,
        path,
    }
}

#[cfg(windows)]
fn attrs(md: &fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes()
}

#[cfg(windows)]
fn hidden_system(_name: &str, md: &fs::Metadata) -> (bool, bool) {
    let a = attrs(md);
    (a & 0x2 != 0, a & 0x4 != 0)
}
#[cfg(not(windows))]
fn hidden_system(name: &str, _md: &fs::Metadata) -> (bool, bool) {
    (name.starts_with('.'), false)
}

/// Is the link at `path` pointing to a directory? (Used to let users *explicitly* open
/// junctions/symlinked folders.)
pub fn link_targets_dir(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// Enumerate `dir`, delivering entries in batches of `batch` to `sink`. Returns the number
/// of entries that could not be read. Stops early (returning `Err(Cancelled)`) if `cancel`
/// fires.
pub fn list_dir_streaming(
    dir: &Path,
    batch: usize,
    cancel: &CancelToken,
    sink: impl FnMut(Vec<FileEntry>),
) -> Result<usize> {
    #[cfg(target_os = "linux")]
    {
        list_dir_streaming_linux(dir, batch.max(1), cancel, sink)
    }
    #[cfg(windows)]
    {
        list_dir_streaming_windows(dir, batch.max(1), cancel, sink)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        list_dir_streaming_std(dir, batch.max(1), cancel, sink)
    }
}

#[cfg(target_os = "linux")]
fn statx_unsupported(e: rustix::io::Errno) -> bool {
    matches!(
        e,
        rustix::io::Errno::NOSYS | rustix::io::Errno::PERM | rustix::io::Errno::OPNOTSUPP
    )
}

#[cfg(target_os = "linux")]
fn statx_timestamp_to_system_time(ts: rustix::fs::StatxTimestamp) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    let nsec = ts.tv_nsec.min(999_999_999);
    if ts.tv_sec >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(ts.tv_sec as u64, nsec))
    } else {
        let secs = ts.tv_sec.unsigned_abs();
        if nsec == 0 {
            UNIX_EPOCH.checked_sub(Duration::from_secs(secs))
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(secs))
                .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nsec))))
        }
    }
}

#[cfg(target_os = "linux")]
fn raw_time_to_system_time(sec: i64, nsec: i64) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    let nsec = nsec.clamp(0, 999_999_999) as u32;
    if sec >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(sec as u64, nsec))
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(sec.unsigned_abs()))
            .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nsec))))
    }
}

#[cfg(target_os = "linux")]
fn join_dir_bytes(dir_prefix: &[u8], name_bytes: &[u8]) -> PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let mut full = Vec::with_capacity(dir_prefix.len() + name_bytes.len());
    full.extend_from_slice(dir_prefix);
    full.extend_from_slice(name_bytes);
    PathBuf::from(OsString::from_vec(full))
}

#[cfg(target_os = "linux")]
fn stat_linux_entry(
    dir_fd: &rustix::fd::OwnedFd,
    dir_prefix: &[u8],
    raw_name: &std::ffi::CStr,
    use_statx: &mut bool,
) -> (FileEntry, bool) {
    use rustix::fs::{AtFlags, FileType, StatxFlags, statat, statx};

    let name_bytes = raw_name.to_bytes();
    let path = join_dir_bytes(dir_prefix, name_bytes);
    let name = match std::str::from_utf8(name_bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => String::from_utf8_lossy(name_bytes).into_owned(),
    };
    let hidden = name.starts_with('.');

    if *use_statx {
        const REQUIRED: StatxFlags = StatxFlags::TYPE
            .union(StatxFlags::MODE)
            .union(StatxFlags::SIZE);
        const MASK: StatxFlags = REQUIRED
            .union(StatxFlags::MTIME)
            .union(StatxFlags::BTIME);
        match statx(dir_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW, MASK) {
            Ok(stx) if stx.stx_mask & REQUIRED.bits() == REQUIRED.bits() => {
                let ft = FileType::from_raw_mode(u32::from(stx.stx_mode));
                let kind = match ft {
                    FileType::Symlink => EntryKind::Link,
                    FileType::Directory => EntryKind::Dir,
                    _ => EntryKind::File,
                };
                let ext = if kind == EntryKind::Dir {
                    String::new()
                } else {
                    ext_of_name(&name)
                };
                let size = if kind == EntryKind::File {
                    stx.stx_size
                } else {
                    0
                };
                let modified = if stx.stx_mask & StatxFlags::MTIME.bits() != 0 {
                    statx_timestamp_to_system_time(stx.stx_mtime)
                } else {
                    None
                };
                let created = if stx.stx_mask & StatxFlags::BTIME.bits() != 0 {
                    statx_timestamp_to_system_time(stx.stx_btime)
                } else {
                    None
                };
                let readonly = stx.stx_mode & 0o222 == 0;
                let online_only = crate::cloud::is_simulated(&path);
                return (
                    FileEntry {
                        path,
                        name,
                        kind,
                        size,
                        modified,
                        created,
                        hidden,
                        readonly,
                        system: false,
                        online_only,
                        ext,
                    },
                    false,
                );
            }
            Ok(_) => {
                // Filesystem omitted required statx fields; fall through to statat.
            }
            Err(e) if statx_unsupported(e) => {
                *use_statx = false;
            }
            Err(_) => {
                let ext = ext_of_name(&name);
                return (
                    FileEntry {
                        path,
                        name,
                        kind: EntryKind::File,
                        size: 0,
                        modified: None,
                        created: None,
                        hidden: false,
                        readonly: false,
                        system: false,
                        online_only: false,
                        ext,
                    },
                    true,
                );
            }
        }
    }

    match statat(dir_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let ft = FileType::from_raw_mode(st.st_mode);
            let kind = match ft {
                FileType::Symlink => EntryKind::Link,
                FileType::Directory => EntryKind::Dir,
                _ => EntryKind::File,
            };
            let ext = if kind == EntryKind::Dir {
                String::new()
            } else {
                ext_of_name(&name)
            };
            let size = if kind == EntryKind::File {
                st.st_size.max(0) as u64
            } else {
                0
            };
            let modified = raw_time_to_system_time(st.st_mtime as i64, st.st_mtime_nsec as i64);
            let readonly = st.st_mode & 0o222 == 0;
            let online_only = crate::cloud::is_simulated(&path);
            (
                FileEntry {
                    path,
                    name,
                    kind,
                    size,
                    modified,
                    created: None,
                    hidden,
                    readonly,
                    system: false,
                    online_only,
                    ext,
                },
                false,
            )
        }
        Err(_) => {
            let ext = ext_of_name(&name);
            (
                FileEntry {
                    path,
                    name,
                    kind: EntryKind::File,
                    size: 0,
                    modified: None,
                    created: None,
                    hidden: false,
                    readonly: false,
                    system: false,
                    online_only: false,
                    ext,
                },
                true,
            )
        }
    }
}

#[cfg(target_os = "linux")]
fn list_dir_streaming_linux(
    dir: &Path,
    batch: usize,
    cancel: &CancelToken,
    mut sink: impl FnMut(Vec<FileEntry>),
) -> Result<usize> {
    use rustix::fs::{Mode, OFlags, RawDir, open};
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AOrd};

    cancel.check()?;
    let dir_fd = open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| CoreError::io(dir, std::io::Error::from_raw_os_error(e.raw_os_error())))?;

    let mut dir_prefix = dir.as_os_str().as_bytes().to_vec();
    if !dir_prefix.ends_with(b"/") {
        dir_prefix.push(b'/');
    }

    let mut raw_buf: Vec<MaybeUninit<u8>> = vec![MaybeUninit::uninit(); 64 * 1024];
    let mut rd = RawDir::new(&dir_fd, raw_buf.as_mut_slice());
    let mut out = Vec::with_capacity(batch);
    let mut use_statx = true;
    let mut errors = 0usize;
    let mut seen = 0usize;

    // First batch runs inline on the calling thread: zero thread-spawn overhead for normal
    // directories and minimal time-to-first-batch for huge directories.
    let mut more = false;
    while let Some(item) = rd.next() {
        seen += 1;
        if seen.is_multiple_of(256) {
            cancel.check()?;
        }
        let Ok(de) = item else {
            errors += 1;
            continue;
        };
        let raw_name = de.file_name();
        let bytes = raw_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let (entry, had_err) = stat_linux_entry(&dir_fd, &dir_prefix, raw_name, &mut use_statx);
        if had_err {
            errors += 1;
        }
        out.push(entry);
        if out.len() >= batch {
            sink(std::mem::replace(&mut out, Vec::with_capacity(batch)));
            cancel.check()?;
            more = true;
            break;
        }
    }
    if !more {
        if !out.is_empty() {
            sink(out);
        }
        return Ok(errors);
    }

    // Large directory (> 1 batch): spawn one persistent worker pool for the remainder and
    // feed flat NUL-terminated byte slabs (zero per-entry CString allocations).
    let network = crate::netpath::is_network_path(dir);
    let workers = if network {
        1
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6)
    };
    if workers <= 1 {
        while let Some(item) = rd.next() {
            seen += 1;
            if seen.is_multiple_of(256) {
                cancel.check()?;
            }
            let Ok(de) = item else {
                errors += 1;
                continue;
            };
            let raw_name = de.file_name();
            let bytes = raw_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let (entry, had_err) = stat_linux_entry(&dir_fd, &dir_prefix, raw_name, &mut use_statx);
            if had_err {
                errors += 1;
            }
            out.push(entry);
            if out.len() >= batch {
                sink(std::mem::replace(&mut out, Vec::with_capacity(batch)));
                cancel.check()?;
            }
        }
        if !out.is_empty() {
            sink(out);
        }
        return Ok(errors);
    }

    struct NameSlab {
        seq: usize,
        bytes: Vec<u8>,
        offsets: Vec<u32>,
    }

    let shared_statx = AtomicBool::new(use_statx);
    let read_errors = AtomicUsize::new(0);
    let cancelled_flag = AtomicBool::new(false);

    let dir_fd_ref = &dir_fd;
    let prefix_ref = dir_prefix.as_slice();
    let statx_ref = &shared_statx;
    let read_err_ref = &read_errors;
    let cancel_flag_ref = &cancelled_flag;

    std::thread::scope(|s| {
        // Channels live inside `scope` so `res_rx` is guaranteed to drop before `scope` joins
        // worker threads, preventing deadlock on cancel (`break`) or a `sink` panic.
        let (work_tx, work_rx) = crossbeam_channel::bounded::<NameSlab>(workers * 2);
        let (res_tx, res_rx) =
            crossbeam_channel::bounded::<(usize, Vec<FileEntry>, usize)>(workers * 2);

        // Producer thread: drains remaining dirents from `RawDir` into flat byte slabs.
        s.spawn(move || {
            let mut slab_bytes = Vec::with_capacity(batch * 32);
            let mut slab_offsets = Vec::with_capacity(batch + 1);
            let mut local_seen = 0usize;
            let mut next_seq = 0usize;
            while let Some(item) = rd.next() {
                local_seen += 1;
                if local_seen.is_multiple_of(256) && cancel.is_cancelled() {
                    cancel_flag_ref.store(true, AOrd::Relaxed);
                    return;
                }
                let Ok(de) = item else {
                    read_err_ref.fetch_add(1, AOrd::Relaxed);
                    continue;
                };
                let bytes = de.file_name().to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                slab_offsets.push(slab_bytes.len() as u32);
                slab_bytes.extend_from_slice(bytes);
                slab_bytes.push(0);
                if slab_offsets.len() >= batch {
                    slab_offsets.push(slab_bytes.len() as u32);
                    let slab = NameSlab {
                        seq: next_seq,
                        bytes: std::mem::replace(&mut slab_bytes, Vec::with_capacity(batch * 32)),
                        offsets: std::mem::replace(
                            &mut slab_offsets,
                            Vec::with_capacity(batch + 1),
                        ),
                    };
                    next_seq += 1;
                    if work_tx.send(slab).is_err() {
                        return;
                    }
                }
            }
            if !slab_offsets.is_empty() {
                slab_offsets.push(slab_bytes.len() as u32);
                let _ = work_tx.send(NameSlab {
                    seq: next_seq,
                    bytes: slab_bytes,
                    offsets: slab_offsets,
                });
            }
        });

        // Persistent worker threads: stat slabs in parallel with zero per-entry CString allocs.
        for _ in 0..workers {
            let rx = work_rx.clone();
            let tx = res_tx.clone();
            s.spawn(move || {
                let mut local_statx = statx_ref.load(AOrd::Relaxed);
                while let Ok(slab) = rx.recv() {
                    if cancel.is_cancelled() {
                        cancel_flag_ref.store(true, AOrd::Relaxed);
                        return;
                    }
                    let count = slab.offsets.len().saturating_sub(1);
                    let mut entries = Vec::with_capacity(count);
                    let mut local_errs = 0usize;
                    for i in 0..count {
                        let start = slab.offsets[i] as usize;
                        let end = slab.offsets[i + 1] as usize;
                        let cstr = CStr::from_bytes_with_nul(&slab.bytes[start..end])
                            .expect("NUL-terminated dirent name");
                        let (entry, had_err) =
                            stat_linux_entry(dir_fd_ref, prefix_ref, cstr, &mut local_statx);
                        if had_err {
                            local_errs += 1;
                        }
                        entries.push(entry);
                    }
                    if !local_statx {
                        statx_ref.store(false, AOrd::Relaxed);
                    }
                    if tx.send((slab.seq, entries, local_errs)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(work_rx);
        drop(res_tx);

        // Calling thread delivers completed batches in deterministic dirent order.
        // Moving `res_rx` into this inner block ensures it drops immediately on break or panic
        // before `std::thread::scope` joins the spawned threads.
        {
            let rx = res_rx;
            let mut pending = std::collections::BTreeMap::<usize, (Vec<FileEntry>, usize)>::new();
            let mut expected_seq = 0usize;
            while let Ok((seq, entries, batch_errs)) = rx.recv() {
                if seq == expected_seq {
                    errors += batch_errs;
                    sink(entries);
                    expected_seq += 1;
                    while let Some((e, berr)) = pending.remove(&expected_seq) {
                        errors += berr;
                        sink(e);
                        expected_seq += 1;
                    }
                } else {
                    pending.insert(seq, (entries, batch_errs));
                }
                if cancel.is_cancelled() {
                    cancel_flag_ref.store(true, AOrd::Relaxed);
                    break;
                }
            }
        }
    });

    errors += read_errors.load(AOrd::Relaxed);
    if cancelled_flag.load(AOrd::Relaxed) || cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    Ok(errors)
}

#[cfg(windows)]
fn filetime_to_system_time(ft: windows::Win32::Foundation::FILETIME) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    if ticks == 0 {
        return None;
    }
    if ticks >= EPOCH_DIFF_100NS {
        let rel = ticks - EPOCH_DIFF_100NS;
        UNIX_EPOCH.checked_add(Duration::new(rel / 10_000_000, ((rel % 10_000_000) * 100) as u32))
    } else {
        let rel = EPOCH_DIFF_100NS - ticks;
        UNIX_EPOCH.checked_sub(Duration::new(rel / 10_000_000, ((rel % 10_000_000) * 100) as u32))
    }
}

#[cfg(windows)]
fn list_dir_streaming_windows(
    dir: &Path,
    batch: usize,
    cancel: &CancelToken,
    mut sink: impl FnMut(Vec<FileEntry>),
) -> Result<usize> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES};
    use windows::Win32::Storage::FileSystem::{
        FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch,
        FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
    };
    use windows::core::PCWSTR;

    const READONLY: u32 = 0x1;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    const DIRECTORY: u32 = 0x10;
    const REPARSE_POINT: u32 = 0x400;
    const NAME_SURROGATE: u32 = 0x2000_0000;

    cancel.check()?;
    let network = crate::netpath::is_network_path(dir);

    let mut pattern: Vec<u16> = crate::paths::to_extended_length(dir)
        .as_os_str()
        .encode_wide()
        .collect();
    if !matches!(pattern.last(), Some(&c) if c == u16::from(b'\\') || c == u16::from(b'/')) {
        pattern.push(u16::from(b'\\'));
    }
    pattern.extend([u16::from(b'*'), 0]);

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated and `data` is a valid WIN32_FIND_DATAW.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) => h,
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(0),
        Err(e) => {
            let code = e.code().0 as u32;
            let raw = if code & 0xFFFF_0000 == 0x8007_0000 {
                (code & 0xFFFF) as i32
            } else {
                code as i32
            };
            return Err(CoreError::io(dir, std::io::Error::from_raw_os_error(raw)));
        }
    };

    struct FindGuard(windows::Win32::Foundation::HANDLE);
    impl Drop for FindGuard {
        fn drop(&mut self) {
            // SAFETY: handle opened by FindFirstFileExW, closed once.
            let _ = unsafe { FindClose(self.0) };
        }
    }
    let _guard = FindGuard(handle);

    let mut buf = Vec::with_capacity(batch);
    let mut errors = 0usize;
    let mut seen = 0usize;
    let dot = u16::from(b'.');

    loop {
        if seen.is_multiple_of(256) {
            cancel.check()?;
        }
        seen += 1;
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let wide_name = &data.cFileName[..len];
        if wide_name != [dot] && wide_name != [dot, dot] {
            let os_name = std::ffi::OsString::from_wide(wide_name);
            let path = dir.join(&os_name);
            let name = os_name.to_string_lossy().into_owned();
            let a = data.dwFileAttributes;
            let is_link = a & REPARSE_POINT != 0 && data.dwReserved0 & NAME_SURROGATE != 0;
            let kind = if is_link {
                EntryKind::Link
            } else if a & DIRECTORY != 0 {
                EntryKind::Dir
            } else {
                EntryKind::File
            };
            let ext = if kind == EntryKind::Dir {
                String::new()
            } else {
                ext_of_name(&name)
            };
            let online_only = crate::cloud::is_online_only_attrs(a)
                || crate::cloud::is_simulated(&path);
            let raw_size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
            let size = if kind == EntryKind::File {
                if !network && raw_size == 0 && !online_only {
                    live_file_size(&path, 0, false, false)
                } else {
                    raw_size
                }
            } else {
                0
            };
            buf.push(FileEntry {
                path,
                name,
                kind,
                size,
                modified: filetime_to_system_time(data.ftLastWriteTime),
                created: filetime_to_system_time(data.ftCreationTime),
                hidden: a & HIDDEN != 0,
                readonly: a & READONLY != 0,
                system: a & SYSTEM != 0,
                online_only,
                ext,
            });
            if buf.len() >= batch {
                sink(std::mem::replace(&mut buf, Vec::with_capacity(batch)));
            }
        }
        // SAFETY: `handle` is open and `data` is valid.
        if let Err(e) = unsafe { FindNextFileW(handle, &mut data) } {
            if e.code() != ERROR_NO_MORE_FILES.to_hresult() {
                errors += 1;
            }
            break;
        }
    }
    if !buf.is_empty() {
        sink(buf);
    }
    Ok(errors)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn list_dir_streaming_std(
    dir: &Path,
    batch: usize,
    cancel: &CancelToken,
    mut sink: impl FnMut(Vec<FileEntry>),
) -> Result<usize> {
    let rd = fs::read_dir(dir).map_err(|e| CoreError::io(dir, e))?;
    let network = crate::netpath::is_network_path(dir);
    let mut buf = Vec::with_capacity(batch);
    let mut errors = 0;
    for (i, item) in rd.enumerate() {
        if i % 256 == 0 {
            cancel.check()?;
        }
        let Ok(de) = item else {
            errors += 1;
            continue;
        };
        let name = de.file_name().to_string_lossy().into_owned();
        match de.metadata() {
            Ok(md) => buf.push(entry_from_listed_metadata(de.path(), name, &md, !network)),
            Err(_) => {
                errors += 1;
                let path = de.path();
                let ext = ext_of_name(&name);
                buf.push(FileEntry {
                    path,
                    name,
                    kind: EntryKind::File,
                    size: 0,
                    modified: None,
                    created: None,
                    hidden: false,
                    readonly: false,
                    system: false,
                    online_only: false,
                    ext,
                });
            }
        }
        if buf.len() >= batch {
            sink(std::mem::replace(&mut buf, Vec::with_capacity(batch)));
        }
    }
    if !buf.is_empty() {
        sink(buf);
    }
    Ok(errors)
}

/// Convenience: list a whole directory into a vector.
pub fn list_dir(dir: &Path) -> Result<Vec<FileEntry>> {
    let mut out = Vec::new();
    list_dir_streaming(dir, 4096, &CancelToken::new(), |b| out.extend(b))?;
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SortKey {
    #[default]
    Name,
    Size,
    Modified,
    Created,
    Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortSpec {
    pub key: SortKey,
    pub descending: bool,
    pub dirs_first: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            key: SortKey::Name,
            descending: false,
            dirs_first: true,
        }
    }
}

/// Explorer-style "natural" comparison: case-insensitive, digit runs compared numerically
/// ("IMG_9.jpg" < "IMG_10.jpg"). Zero heap allocations.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut ai, mut bi) = (0usize, 0usize);
    loop {
        match (ab.get(ai).copied(), bb.get(bi).copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let a_start = ai;
                while ai < ab.len() && ab[ai].is_ascii_digit() {
                    ai += 1;
                }
                let b_start = bi;
                while bi < bb.len() && bb[bi].is_ascii_digit() {
                    bi += 1;
                }
                let mut ta = a_start;
                while ta < ai && ab[ta] == b'0' {
                    ta += 1;
                }
                let mut tb = b_start;
                while tb < bi && bb[tb] == b'0' {
                    tb += 1;
                }
                let o = (ai - ta)
                    .cmp(&(bi - tb))
                    .then_with(|| ab[ta..ai].cmp(&bb[tb..bi]));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) if x < 0x80 && y < 0x80 => {
                if x != y {
                    let o = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                ai += 1;
                bi += 1;
            }
            (Some(x), Some(y)) => {
                // Fast skip for identical multi-byte UTF-8 characters (avoids UTF-8 decode +
                // Unicode case-table lookup on shared Unicode prefixes like "Päivä_").
                if x == y && x >= 0x80 {
                    let w = if x < 0xE0 {
                        2
                    } else if x < 0xF0 {
                        3
                    } else {
                        4
                    };
                    if ai + w <= ab.len()
                        && bi + w <= bb.len()
                        && ab[ai..ai + w] == bb[bi..bi + w]
                    {
                        ai += w;
                        bi += w;
                        continue;
                    }
                }
                let xc = a[ai..].chars().next().unwrap();
                let yc = b[bi..].chars().next().unwrap();
                if xc != yc {
                    let o = xc.to_lowercase().cmp(yc.to_lowercase());
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                ai += xc.len_utf8();
                bi += yc.len_utf8();
            }
        }
    }
}

pub fn sort_entries(entries: &mut [FileEntry], spec: SortSpec) {
    if entries.len() <= 1 {
        return;
    }
    // Fast O(N) check: skip driftsort setup entirely when already ordered.
    if entries
        .windows(2)
        .all(|w| compare_entries(&w[0], &w[1], spec) != Ordering::Greater)
    {
        return;
    }
    entries.sort_by(|a, b| compare_entries(a, b, spec));
}

#[inline]
fn compare_entries(a: &FileEntry, b: &FileEntry, spec: SortSpec) -> Ordering {
    if spec.dirs_first {
        let (ad, bd) = (a.kind != EntryKind::File, b.kind != EntryKind::File);
        if ad != bd {
            return bd.cmp(&ad);
        }
    }
    let o = match spec.key {
        SortKey::Name => natural_cmp(&a.name, &b.name),
        SortKey::Size => a.size.cmp(&b.size).then_with(|| natural_cmp(&a.name, &b.name)),
        SortKey::Modified => a
            .modified
            .cmp(&b.modified)
            .then_with(|| natural_cmp(&a.name, &b.name)),
        SortKey::Created => a
            .created
            .cmp(&b.created)
            .then_with(|| natural_cmp(&a.name, &b.name)),
        SortKey::Type => a.ext.cmp(&b.ext).then_with(|| natural_cmp(&a.name, &b.name)),
    };
    if spec.descending { o.reverse() } else { o }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["IMG_10.jpg", "img_9.jpg", "IMG_100.jpg", "a", "B"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["a", "B", "img_9.jpg", "IMG_10.jpg", "IMG_100.jpg"]);
    }

    #[test]
    fn lists_unicode_and_streams_batches() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..1000 {
            fs::write(d.path().join(format!("файл_{i}_日本.txt")), b"x").unwrap();
        }
        fs::create_dir(d.path().join("sub")).unwrap();
        let mut batches = 0;
        let mut all = Vec::new();
        let errs = list_dir_streaming(d.path(), 100, &CancelToken::new(), |b| {
            batches += 1;
            all.extend(b)
        })
        .unwrap();
        assert_eq!(errs, 0);
        assert_eq!(all.len(), 1001);
        assert!(batches >= 10);
        sort_entries(&mut all, SortSpec::default());
        assert!(all[0].is_dir());
        assert_eq!(all[1].ext, "txt");
    }

    #[cfg(all(test, unix))]
    #[test]
    fn dot_names_are_hidden_on_unix() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join(".gitignore"), b"x").unwrap();
        fs::write(d.path().join("photo.jpg"), b"x").unwrap();
        fs::create_dir(d.path().join(".cache")).unwrap();
        let hidden = |name: &str| entry_for_path(&d.path().join(name)).unwrap().hidden;
        assert!(hidden(".gitignore"));
        assert!(hidden(".cache"), "hidden folders too");
        assert!(!hidden("photo.jpg"));
        // Unix has no system attribute.
        assert!(!entry_for_path(&d.path().join(".gitignore")).unwrap().system);
    }

    #[cfg(windows)]
    #[test]
    fn junctions_are_links() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target");
        fs::create_dir(&target).unwrap();
        let j = d.path().join("junction");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&j)
            .arg(&target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            return; // mklink unavailable in this environment
        }
        let e = entry_for_path(&j).unwrap();
        assert_eq!(e.kind, EntryKind::Link);
        assert!(link_targets_dir(&j));
        assert_eq!(entry_for_path(&target).unwrap().kind, EntryKind::Dir);
    }

    #[test]
    fn a_file_still_being_written_is_listed_with_its_live_size() {
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("recording.mp4");
        // The handle stays open, as a recorder's or a copy's would: NTFS has not yet put
        // the new size into the directory entry the listing reads.
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&vec![7u8; 300_000]).unwrap();
        file.flush().unwrap();
        let listed = list_dir(d.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].size, 300_000);
        drop(file);
    }

    #[test]
    fn live_size_keeps_listed_sizes_and_skips_cloud_and_network_files() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("a.bin");
        fs::write(&path, vec![1u8; 10]).unwrap();
        assert_eq!(live_file_size(&path, 5, false, false), 5);
        assert_eq!(live_file_size(&path, 0, false, false), 10);
        assert_eq!(live_file_size(&path, 0, true, false), 0);
        assert_eq!(live_file_size(&path, 0, false, true), 0);
        assert_eq!(live_file_size(&d.path().join("gone"), 0, false, false), 0);
    }

    #[test]
    fn cancel_stops_listing() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..600 {
            fs::write(d.path().join(format!("{i}")), b"").unwrap();
        }
        let c = CancelToken::new();
        c.cancel();
        assert!(matches!(
            list_dir_streaming(d.path(), 10, &c, |_| {}),
            Err(CoreError::Cancelled)
        ));
    }

    fn reference_natural_cmp(a: &str, b: &str) -> Ordering {
        let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
        loop {
            match (ai.peek().copied(), bi.peek().copied()) {
                (None, None) => return a.cmp(b),
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                    let mut na = String::new();
                    while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                        na.push(c);
                        ai.next();
                    }
                    let mut nb = String::new();
                    while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                        nb.push(c);
                        bi.next();
                    }
                    let ta = na.trim_start_matches('0');
                    let tb = nb.trim_start_matches('0');
                    let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                (Some(x), Some(y)) => {
                    let o = x.to_lowercase().cmp(y.to_lowercase());
                    if o != Ordering::Equal {
                        return o;
                    }
                    ai.next();
                    bi.next();
                }
            }
        }
    }

    #[test]
    fn natural_cmp_and_key_sort_match_reference_across_edge_cases() {
        let samples = [
            "",
            "0",
            "00",
            "000",
            "1",
            "01",
            "001",
            "2",
            "9",
            "10",
            "010",
            "100",
            "999999999999999999999999999999",
            "1000000000000000000000000000000",
            "a",
            "A",
            "a0",
            "a00",
            "a0a",
            "a00b",
            "a1",
            "a1a",
            "a10",
            "a.",
            "a/",
            "a:",
            "a_",
            "IMG_9.jpg",
            "img_10.JPG",
            "IMG_0010.jpg",
            "Päivä_000001_東京.jpg",
            "Päivä_000010_東京.jpg",
            "päivä_2_東京.jpg",
            "Ärger_2.cr3",
            "ärger_10.cr3",
            "файл_9.txt",
            "файл_10.txt",
            "Kelvin_2.txt",
            "kelvin_10.txt",
        ];
        for &a in &samples {
            for &b in &samples {
                assert_eq!(
                    natural_cmp(a, b),
                    reference_natural_cmp(a, b),
                    "natural_cmp({a:?}, {b:?})"
                );
            }
        }

        // Test small, medium (single-thread key sort), and large (parallel key sort) slices
        // plus multi-char lowercase fallback (`İ`).
        for (count, include_dotted_i) in [(64, false), (300, false), (5000, false), (300, true)] {
            let mut entries: Vec<FileEntry> = (0..count)
                .map(|i| {
                    let base = if include_dotted_i && i == 17 {
                        "İstanbul_002.jpg".to_string()
                    } else {
                        format!("{}_{:06}.jpg", samples[(i * 7) % samples.len()], (count - i) % 137)
                    };
                    FileEntry {
                        path: PathBuf::from(&base),
                        name: base,
                        kind: if i % 19 == 0 {
                            EntryKind::Dir
                        } else {
                            EntryKind::File
                        },
                        size: (i * 31 % 997) as u64,
                        modified: None,
                        created: None,
                        hidden: false,
                        readonly: false,
                        system: false,
                        online_only: false,
                        ext: "jpg".to_string(),
                    }
                })
                .collect();
            for spec in [
                SortSpec::default(),
                SortSpec {
                    key: SortKey::Name,
                    descending: true,
                    dirs_first: true,
                },
                SortSpec {
                    key: SortKey::Name,
                    descending: false,
                    dirs_first: false,
                },
                SortSpec {
                    key: SortKey::Size,
                    descending: true,
                    dirs_first: true,
                },
            ] {
                let mut expected = entries.clone();
                expected.sort_by(|a, b| {
                    if spec.dirs_first {
                        let (ad, bd) = (a.kind != EntryKind::File, b.kind != EntryKind::File);
                        if ad != bd {
                            return bd.cmp(&ad);
                        }
                    }
                    let o = match spec.key {
                        SortKey::Name => reference_natural_cmp(&a.name, &b.name),
                        SortKey::Size => a.size.cmp(&b.size),
                        SortKey::Modified => a.modified.cmp(&b.modified),
                        SortKey::Created => a.created.cmp(&b.created),
                        SortKey::Type => a.ext.cmp(&b.ext),
                    }
                    .then_with(|| reference_natural_cmp(&a.name, &b.name));
                    if spec.descending { o.reverse() } else { o }
                });
                let mut got = entries.clone();
                sort_entries(&mut got, spec);
                assert_eq!(got, expected, "count={count} dotted_i={include_dotted_i} spec={spec:?}");
            }
            entries.clear();
        }
    }

    #[cfg(unix)]
    #[test]
    fn list_dir_streaming_matches_entry_for_path_including_links_and_unicode() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target_dir");
        fs::create_dir(&target).unwrap();
        fs::write(d.path().join("Päivä_01_東京.CR3"), b"rawbytes").unwrap();
        fs::write(d.path().join("empty.txt"), b"").unwrap();
        fs::write(d.path().join(".hidden"), b"h").unwrap();
        std::os::unix::fs::symlink(&target, d.path().join("dir_link")).unwrap();
        std::os::unix::fs::symlink(d.path().join("missing_target"), d.path().join("broken_link"))
            .unwrap();

        let mut listed = list_dir(d.path()).unwrap();
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(listed.len(), 6);
        for item in &listed {
            let single = entry_for_path(&item.path).unwrap();
            assert_eq!(item.name, single.name);
            assert_eq!(item.kind, single.kind);
            assert_eq!(item.size, single.size);
            assert_eq!(item.hidden, single.hidden);
            assert_eq!(item.readonly, single.readonly);
            assert_eq!(item.ext, single.ext);
        }
        assert_eq!(
            listed.iter().find(|e| e.name == "dir_link").unwrap().kind,
            EntryKind::Link
        );
        assert_eq!(
            listed.iter().find(|e| e.name == "broken_link").unwrap().kind,
            EntryKind::Link
        );
    }

    #[test]
    fn cancel_inside_sink_does_not_deadlock_worker_pool() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..800 {
            fs::write(d.path().join(format!("f_{i:04}.txt")), b"x").unwrap();
        }
        let cancel = CancelToken::new();
        let mut batches = 0usize;
        let res = list_dir_streaming(d.path(), 16, &cancel, |_| {
            batches += 1;
            if batches == 2 {
                // Give workers time to fill the bounded result channel before cancelling.
                std::thread::sleep(std::time::Duration::from_millis(20));
                cancel.cancel();
            }
        });
        assert!(matches!(res, Err(CoreError::Cancelled)));
    }

    #[test]
    fn panic_inside_sink_does_not_deadlock_worker_pool() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..800 {
            fs::write(d.path().join(format!("p_{i:04}.txt")), b"x").unwrap();
        }
        let cancel = CancelToken::new();
        let mut batches = 0usize;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = list_dir_streaming(d.path(), 16, &cancel, |_| {
                batches += 1;
                if batches == 2 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    panic!("simulated sink failure");
                }
            });
        }));
        assert!(res.is_err());
    }
}
