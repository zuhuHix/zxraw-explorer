//! Staged duplicate finder and empty-folder finder. **Read-only**: nothing here deletes or
//! modifies files; the UI decides what to do with the groups.
//!
//! Stages (each one only sees candidates that survived the previous one):
//! 1. group by exact size (free: comes from the directory scan)
//! 2. xxh3 partial hash (size + first/last 64 KiB) — cheap, rules out most non-duplicates
//! 3. full BLAKE3 — the actual equality proof (collision-resistant)
//! 4. optional byte-for-byte comparison, for users who want certainty without trusting a hash

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cloud::{background_read_allowed, is_online_only_metadata};
use crate::error::{CoreError, Result};
use crate::hashing::{self, Digest};
use crate::netpath::is_network_path;
use crate::netpolicy::{NETWORK_HASH_WORKERS, NETWORK_SCAN_WORKERS, pick_workers};
use crate::ops::{JobCtx, NodeKind, OpIssue, WalkItem, node_kind, walk_tree};
use crate::paths;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DupOptions {
    /// Ignore files smaller than this (bytes).
    pub min_size: u64,
    /// Report zero-byte files as one duplicate group (they are trivially identical).
    pub include_empty: bool,
    /// After BLAKE3, confirm groups by comparing bytes.
    pub byte_compare: bool,
}

impl Default for DupOptions {
    fn default() -> Self {
        Self {
            min_size: 1,
            include_empty: false,
            byte_compare: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub size: u64,
    /// BLAKE3 of the content (`None` for the zero-byte group).
    pub hash: Option<Digest>,
    /// Sorted paths, at least two.
    pub files: Vec<PathBuf>,
}

impl DuplicateGroup {
    /// Bytes reclaimable by keeping one copy.
    pub fn wasted_bytes(&self) -> u64 {
        self.size * (self.files.len() as u64).saturating_sub(1)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DupReport {
    /// Sorted by wasted bytes, largest first.
    pub groups: Vec<DuplicateGroup>,
    pub files_scanned: u64,
    /// Candidates remaining after each stage: [size, partial hash, full hash].
    pub stage_candidates: [u64; 3],
    /// Wall-clock time per stage: [walk + size grouping, partial hash, full hash, byte
    /// comparison]. The byte-comparison slot stays zero unless `byte_compare` is set.
    pub stage_times: [Duration; 4],
    pub links_skipped: u64,
    /// Candidates never read because they are online-only cloud placeholders (or their
    /// attributes could not be read). Files with no same-size peer are not checked.
    #[serde(default)]
    pub skipped_online_only: u64,
    pub errors: Vec<OpIssue>,
}

/// Drop roots that are inside other roots so no file is counted twice.
fn dedupe_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let canon: Vec<PathBuf> = roots
        .iter()
        .map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone()))
        .collect();
    let mut keep = Vec::new();
    for (i, r) in canon.iter().enumerate() {
        let covered = canon
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && paths::is_within(o, r) && (!paths::paths_equal(o, r) || j < i));
        if !covered {
            keep.push(roots[i].clone());
        }
    }
    keep
}

/// Collect regular files under `roots` (a root may also be a single file). A root that is an
/// online-only cloud placeholder is counted in `online_only` and not passed on. Files found by
/// the walk are checked live just before they are hashed (see `find_duplicates`).
fn collect_files_parallel(
    roots: &[PathBuf],
    threads: usize,
    ctx: &JobCtx<'_>,
    errors: &mut Vec<OpIssue>,
    links: &mut u64,
    online_only: &mut u64,
    mut f: impl FnMut(PathBuf, u64),
) -> Result<()> {
    let mut initial_dirs = Vec::new();
    for root in roots {
        ctx.cancel.check()?;
        let md = match std::fs::symlink_metadata(root) {
            Ok(m) => m,
            Err(e) => {
                errors.push(OpIssue::new(root, CoreError::io(root, e).to_string()));
                continue;
            }
        };
        match node_kind(&md) {
            NodeKind::File if is_online_only_metadata(root, &md) => *online_only += 1,
            NodeKind::File => f(root.clone(), md.len()),
            NodeKind::Link => *links += 1,
            NodeKind::Dir => initial_dirs.push(root.clone()),
        }
    }
    if initial_dirs.is_empty() {
        return Ok(());
    }

    use parking_lot::{Condvar, Mutex};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DirState {
        queue: VecDeque<PathBuf>,
        active: usize,
        done: bool,
    }

    struct WorkerOut {
        files: Vec<(PathBuf, u64)>,
        links: u64,
        errors: Vec<OpIssue>,
    }

    let state = Mutex::new(DirState {
        queue: initial_dirs.into_iter().collect(),
        active: 0,
        done: false,
    });
    let ready = Condvar::new();
    let cancelled = AtomicUsize::new(0);
    let n_threads = threads.max(1);

    let outputs: Vec<WorkerOut> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..n_threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = WorkerOut {
                        files: Vec::new(),
                        links: 0,
                        errors: Vec::new(),
                    };
                    let mut local_subdirs = Vec::new();
                    loop {
                        let dir = {
                            let mut st = state.lock();
                            loop {
                                if st.done || ctx.cancel.is_cancelled() {
                                    st.done = true;
                                    ready.notify_all();
                                    return out;
                                }
                                if let Some(d) = st.queue.pop_back() {
                                    st.active += 1;
                                    break d;
                                }
                                if st.active == 0 {
                                    st.done = true;
                                    ready.notify_all();
                                    return out;
                                }
                                ready.wait(&mut st);
                            }
                        };
                        local_subdirs.clear();
                        let before_files = out.files.len();
                        let res = scan_dir_for_dupes(
                            &dir,
                            ctx.cancel,
                            &mut out.files,
                            &mut local_subdirs,
                            &mut out.links,
                            &mut out.errors,
                        );
                        let added = (out.files.len() - before_files) as u64;
                        if added > 0 {
                            ctx.progress.add_items(added);
                        }
                        if matches!(res, Err(CoreError::Cancelled)) {
                            cancelled.store(1, Ordering::Relaxed);
                            let mut st = state.lock();
                            st.active -= 1;
                            st.done = true;
                            ready.notify_all();
                            return out;
                        }
                        let mut st = state.lock();
                        st.active -= 1;
                        let pushed = local_subdirs.len();
                        for sub in local_subdirs.drain(..) {
                            st.queue.push_back(sub);
                        }
                        if pushed == 1 {
                            ready.notify_one();
                        } else if pushed > 1 {
                            ready.notify_all();
                        } else if st.active == 0 && st.queue.is_empty() {
                            st.done = true;
                            ready.notify_all();
                        }
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("duplicate walk worker panicked"))
            .collect()
    });

    if cancelled.load(Ordering::Relaxed) != 0 || ctx.cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    for out in outputs {
        *links += out.links;
        errors.extend(out.errors);
        for (path, size) in out.files {
            f(path, size);
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn scan_dir_for_dupes(
    dir: &Path,
    cancel: &forge_jobs::CancelToken,
    files: &mut Vec<(PathBuf, u64)>,
    subdirs: &mut Vec<PathBuf>,
    links: &mut u64,
    errors: &mut Vec<OpIssue>,
) -> Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, StatxFlags, open, statat, statx};
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let dir_fd = match open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let io_err = io::Error::from_raw_os_error(e.raw_os_error());
            errors.push(OpIssue::new(dir, CoreError::io(dir, io_err).to_string()));
            return Ok(());
        }
    };
    let stat_fd = match rustix::io::dup(&dir_fd) {
        Ok(fd) => fd,
        Err(e) => {
            let io_err = io::Error::from_raw_os_error(e.raw_os_error());
            errors.push(OpIssue::new(dir, CoreError::io(dir, io_err).to_string()));
            return Ok(());
        }
    };
    let mut rd = match Dir::new(dir_fd) {
        Ok(r) => r,
        Err(e) => {
            let io_err = io::Error::from_raw_os_error(e.raw_os_error());
            errors.push(OpIssue::new(dir, CoreError::io(dir, io_err).to_string()));
            return Ok(());
        }
    };

    let mut dir_prefix = dir.as_os_str().as_bytes().to_vec();
    if !dir_prefix.ends_with(b"/") {
        dir_prefix.push(b'/');
    }
    let mut use_statx = true;
    let mut seen = 0usize;

    while let Some(item) = rd.next() {
        seen += 1;
        if seen.is_multiple_of(512) {
            cancel.check()?;
        }
        let de = match item {
            Ok(d) => d,
            Err(e) => {
                let io_err = io::Error::from_raw_os_error(e.raw_os_error());
                errors.push(OpIssue::new(dir, CoreError::io(dir, io_err).to_string()));
                continue;
            }
        };
        let raw_name = de.file_name();
        let bytes = raw_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let make_path = || {
            let mut full = Vec::with_capacity(dir_prefix.len() + bytes.len());
            full.extend_from_slice(&dir_prefix);
            full.extend_from_slice(bytes);
            PathBuf::from(OsString::from_vec(full))
        };
        match de.file_type() {
            FileType::Symlink => *links += 1,
            FileType::Directory => subdirs.push(make_path()),
            FileType::RegularFile => {
                let sz = if use_statx {
                    match statx(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::SIZE) {
                        Ok(stx) if stx.stx_mask & StatxFlags::SIZE.bits() != 0 => Ok(stx.stx_size),
                        Ok(_) => statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW)
                            .map(|st| st.st_size.max(0) as u64),
                        Err(e)
                            if matches!(
                                e,
                                rustix::io::Errno::NOSYS
                                    | rustix::io::Errno::PERM
                                    | rustix::io::Errno::OPNOTSUPP
                            ) =>
                        {
                            use_statx = false;
                            statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW)
                                .map(|st| st.st_size.max(0) as u64)
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW)
                        .map(|st| st.st_size.max(0) as u64)
                };
                let path = make_path();
                match sz {
                    Ok(size) => files.push((path, size)),
                    Err(e) => {
                        let io_err = io::Error::from_raw_os_error(e.raw_os_error());
                        errors.push(OpIssue::new(&path, CoreError::io(&path, io_err).to_string()));
                    }
                }
            }
            _ => {
                const NEED: StatxFlags = StatxFlags::TYPE.union(StatxFlags::SIZE);
                let path = make_path();
                let res = if use_statx {
                    match statx(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW, NEED) {
                        Ok(stx) if stx.stx_mask & NEED.bits() == NEED.bits() => Ok((
                            FileType::from_raw_mode(u32::from(stx.stx_mode)),
                            stx.stx_size,
                        )),
                        Ok(_) => statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW).map(|st| {
                            (
                                FileType::from_raw_mode(st.st_mode),
                                st.st_size.max(0) as u64,
                            )
                        }),
                        Err(e)
                            if matches!(
                                e,
                                rustix::io::Errno::NOSYS
                                    | rustix::io::Errno::PERM
                                    | rustix::io::Errno::OPNOTSUPP
                            ) =>
                        {
                            use_statx = false;
                            statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW).map(|st| {
                                (
                                    FileType::from_raw_mode(st.st_mode),
                                    st.st_size.max(0) as u64,
                                )
                            })
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW).map(|st| {
                        (
                            FileType::from_raw_mode(st.st_mode),
                            st.st_size.max(0) as u64,
                        )
                    })
                };
                match res {
                    Ok((FileType::Symlink, _)) => *links += 1,
                    Ok((FileType::Directory, _)) => subdirs.push(path),
                    Ok((FileType::RegularFile, size)) => files.push((path, size)),
                    Ok(_) => {}
                    Err(e) => {
                        let io_err = io::Error::from_raw_os_error(e.raw_os_error());
                        errors.push(OpIssue::new(&path, CoreError::io(&path, io_err).to_string()));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn scan_dir_for_dupes(
    dir: &Path,
    cancel: &forge_jobs::CancelToken,
    files: &mut Vec<(PathBuf, u64)>,
    subdirs: &mut Vec<PathBuf>,
    links: &mut u64,
    errors: &mut Vec<OpIssue>,
) -> Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            errors.push(OpIssue::new(dir, CoreError::io(dir, e).to_string()));
            return Ok(());
        }
    };
    for (i, item) in rd.enumerate() {
        if i.is_multiple_of(512) {
            cancel.check()?;
        }
        let de = match item {
            Ok(d) => d,
            Err(e) => {
                errors.push(OpIssue::new(dir, CoreError::io(dir, e).to_string()));
                continue;
            }
        };
        let path = de.path();
        match de.metadata() {
            Ok(md) => match node_kind(&md) {
                NodeKind::Link => *links += 1,
                NodeKind::Dir => subdirs.push(path),
                NodeKind::File => files.push((path, md.len())),
            },
            Err(e) => {
                errors.push(OpIssue::new(&path, CoreError::io(&path, e).to_string()));
            }
        }
    }
    Ok(())
}

/// Find duplicate files under `roots`. Links are never followed or reported.
pub fn find_duplicates(
    roots: &[PathBuf],
    opts: &DupOptions,
    ctx: &JobCtx<'_>,
) -> Result<DupReport> {
    let mut report = DupReport::default();
    // Any network root makes the whole scan gentler: the stages mix files from all roots.
    let network = roots.iter().any(|r| is_network_path(r));
    let deduped = dedupe_roots(roots);
    let need_seen = deduped.len() > 1;
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut errors = Vec::new();
    let mut links = 0;
    let mut online_only = 0;
    let stage_start = Instant::now();
    ctx.progress.set_current("scanning");
    let walk_threads = pick_workers(network, io_threads(8), NETWORK_SCAN_WORKERS);
    collect_files_parallel(
        &deduped,
        walk_threads,
        ctx,
        &mut errors,
        &mut links,
        &mut online_only,
        |path, size| {
            report.files_scanned += 1;
            let wanted = if size == 0 {
                opts.include_empty
            } else {
                size >= opts.min_size
            };
            if wanted && (!need_seen || seen.insert(path.clone())) {
                by_size.entry(size).or_default().push(path);
            }
        },
    )?;
    report.links_skipped = links;
    by_size.retain(|_, v| v.len() > 1);
    report.stage_candidates[0] = by_size.values().map(|v| v.len() as u64).sum();
    report.stage_times[0] = stage_start.elapsed();

    let mut groups = Vec::new();
    if let Some(mut empty) = by_size.remove(&0) {
        empty.sort();
        groups.push(DuplicateGroup {
            size: 0,
            hash: None,
            files: empty,
        });
    }

    // Stage 2: partial hash. Dominated by per-file open latency, so files are opened on
    // several threads at once with one reusable 128 KiB read buffer per worker thread.
    let stage_start = Instant::now();
    ctx.progress.set_current("comparing file starts and ends");
    let mut by_partial: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
    let items: Vec<(u64, PathBuf)> = by_size
        .into_iter()
        .flat_map(|(size, files)| files.into_iter().map(move |p| (size, p)))
        .collect();
    let hashed = par_map_with_init(
        &items,
        pick_workers(network, io_threads(8), NETWORK_SCAN_WORKERS),
        || vec![0u8; (hashing::PARTIAL_BYTES * 2) as usize + 1],
        |buf, &(size, ref p)| {
            if ctx.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            // Checked live at the moment of reading: an online-only file would download.
            if !background_read_allowed(p) {
                return Ok(None);
            }
            hashing::partial_hash_known_size(p, size, buf).map(Some)
        },
    );
    ctx.cancel.check()?;
    for ((size, p), r) in items.into_iter().zip(hashed) {
        match r {
            Ok(Some(h)) => by_partial.entry((size, h)).or_default().push(p),
            Ok(None) => online_only += 1,
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(e) => errors.push(OpIssue::new(&p, e.to_string())),
        }
    }
    by_partial.retain(|_, v| v.len() > 1);
    report.stage_candidates[1] = by_partial.values().map(|v| v.len() as u64).sum();
    report.stage_times[1] = stage_start.elapsed();

    // Stage 3: full BLAKE3.
    let stage_start = Instant::now();
    ctx.progress.set_current("hashing candidates");
    let total: u64 = by_partial
        .iter()
        .map(|((s, _), v)| s * v.len() as u64)
        .sum();
    ctx.progress.add_total_bytes(total);
    let mut by_full: HashMap<(u64, Digest), Vec<PathBuf>> = HashMap::new();
    let items: Vec<(u64, PathBuf)> = by_partial
        .into_iter()
        .flat_map(|((size, _), files)| files.into_iter().map(move |p| (size, p)))
        .collect();
    // Fewer threads here: these are full reads, and too many would thrash spinning disks.
    let hashed = par_map(
        &items,
        pick_workers(network, io_threads(4), NETWORK_HASH_WORKERS),
        |(_, p)| {
            if !background_read_allowed(p) {
                return Ok(None);
            }
            hashing::hash_file(p, ctx.cancel, Some(ctx.progress)).map(Some)
        },
    );
    for ((size, p), r) in items.into_iter().zip(hashed) {
        match r {
            Ok(Some(h)) => by_full.entry((size, h)).or_default().push(p),
            Ok(None) => online_only += 1,
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(e) => errors.push(OpIssue::new(&p, e.to_string())),
        }
    }
    by_full.retain(|_, v| v.len() > 1);
    report.stage_candidates[2] = by_full.values().map(|v| v.len() as u64).sum();
    report.stage_times[2] = stage_start.elapsed();

    // Stage 4: optional byte comparison (splits groups on mismatch).
    let stage_start = Instant::now();
    for ((size, hash), mut files) in by_full {
        files.sort();
        let parts = if opts.byte_compare {
            ctx.progress.set_current("comparing bytes");
            split_by_bytes(files, ctx, &mut errors)?
        } else {
            vec![files]
        };
        for files in parts.into_iter().filter(|g| g.len() > 1) {
            groups.push(DuplicateGroup {
                size,
                hash: Some(hash),
                files,
            });
        }
    }
    groups.sort_by(|a, b| {
        b.wasted_bytes()
            .cmp(&a.wasted_bytes())
            .then_with(|| a.files.cmp(&b.files))
    });
    report.stage_times[3] = stage_start.elapsed();
    report.skipped_online_only = online_only;
    report.groups = groups;
    report.errors = errors;
    Ok(report)
}

fn io_threads(max: usize) -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, max)
}

/// Map `f` over `items` on up to `threads` scoped threads; results keep input order.
fn par_map<T: Sync, R: Send>(items: &[T], threads: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    par_map_with_init(items, threads, || (), |(), item| f(item))
}

/// Like [`par_map`] with per-thread scratch state initialized once per worker and chunked
/// work-stealing to minimize atomic contention.
fn par_map_with_init<T: Sync, S, R: Send>(
    items: &[T],
    threads: usize,
    init: impl Fn() -> S + Sync,
    f: impl Fn(&mut S, &T) -> R + Sync,
) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if items.len() < 64 || threads <= 1 {
        let mut state = init();
        return items.iter().map(|it| f(&mut state, it)).collect();
    }
    const CHUNK: usize = 16;
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    let chunks: Vec<Vec<(usize, R)>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads.min(items.len()))
            .map(|_| {
                s.spawn(|| {
                    let mut state = init();
                    let mut local = Vec::new();
                    loop {
                        let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                        if start >= items.len() {
                            break;
                        }
                        let end = (start + CHUNK).min(items.len());
                        for (offset, item) in items[start..end].iter().enumerate() {
                            local.push((start + offset, f(&mut state, item)));
                        }
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("duplicate scan worker panicked"))
            .collect()
    });
    for (i, r) in chunks.into_iter().flatten() {
        out[i] = Some(r);
    }
    out.into_iter()
        .map(|r| r.expect("every index produced"))
        .collect()
}

fn split_by_bytes(
    files: Vec<PathBuf>,
    ctx: &JobCtx<'_>,
    errors: &mut Vec<OpIssue>,
) -> Result<Vec<Vec<PathBuf>>> {
    let mut groups: Vec<Vec<PathBuf>> = Vec::new();
    'next: for f in files {
        for g in groups.iter_mut() {
            match files_equal(&g[0], &f, ctx) {
                Ok(true) => {
                    g.push(f);
                    continue 'next;
                }
                Ok(false) => {}
                Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                Err(e) => {
                    errors.push(OpIssue::new(&f, e.to_string()));
                    continue 'next;
                }
            }
        }
        groups.push(vec![f]);
    }
    Ok(groups)
}

/// Byte-for-byte equality of two files.
pub fn files_equal(a: &Path, b: &Path, ctx: &JobCtx<'_>) -> Result<bool> {
    let mut fa = File::open(a).map_err(|e| CoreError::io(a, e))?;
    let mut fb = File::open(b).map_err(|e| CoreError::io(b, e))?;
    let la = fa.metadata().map_err(|e| CoreError::io(a, e))?.len();
    let lb = fb.metadata().map_err(|e| CoreError::io(b, e))?.len();
    if la != lb {
        return Ok(false);
    }
    let mut ba = vec![0u8; 256 * 1024];
    let mut bb = vec![0u8; 256 * 1024];
    loop {
        ctx.cancel.check()?;
        let n = read_full(&mut fa, &mut ba).map_err(|e| CoreError::io(a, e))?;
        let m = read_full(&mut fb, &mut bb).map_err(|e| CoreError::io(b, e))?;
        if n != m || ba[..n] != bb[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Folders below `roots` that contain no files or links at any depth. Only the topmost such
/// folder of each empty subtree is returned (deleting it removes the rest). Roots
/// themselves are never returned. Unreadable folders count as non-empty.
pub fn find_empty_dirs(roots: &[PathBuf], ctx: &JobCtx<'_>) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for root in dedupe_roots(roots) {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut nonempty: HashSet<PathBuf> = HashSet::new();
        let mark = |nonempty: &mut HashSet<PathBuf>, start: &Path| {
            let mut cur = Some(start);
            while let Some(p) = cur {
                if p == root.as_path() || !nonempty.insert(p.to_path_buf()) {
                    break;
                }
                cur = p.parent();
            }
        };
        walk_tree(&root, ctx.cancel, |item| match item {
            WalkItem::Entry(e) if e.is_dir() => dirs.push(e.path.clone()),
            WalkItem::Entry(e) => {
                if let Some(parent) = e.path.parent() {
                    mark(&mut nonempty, parent);
                }
            }
            WalkItem::Error { path, .. } => mark(&mut nonempty, path),
        })?;
        for d in dirs {
            if nonempty.contains(&d) {
                continue;
            }
            let parent_empty = d
                .parent()
                .is_some_and(|p| p != root.as_path() && !nonempty.contains(p));
            if !parent_empty {
                out.push(d);
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_jobs::{CancelToken, Progress};
    use std::fs;

    #[test]
    fn staged_duplicate_detection() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("a/日本")).unwrap();
        fs::create_dir_all(r.join("b")).unwrap();
        let big: Vec<u8> = (0..400_000u32).map(|i| (i % 253) as u8).collect();
        let mut big_mid = big.clone();
        big_mid[200_000] ^= 1; // same size, same ends: survives partial hash, not BLAKE3
        fs::write(r.join("a/1.bin"), &big).unwrap();
        fs::write(r.join("b/1-copy.bin"), &big).unwrap();
        fs::write(r.join("a/日本/1-again.bin"), &big).unwrap();
        fs::write(r.join("b/mid.bin"), &big_mid).unwrap();
        fs::write(r.join("a/small.txt"), b"hello").unwrap();
        fs::write(r.join("b/small.txt"), b"hello").unwrap();
        fs::write(r.join("b/other.txt"), b"world").unwrap(); // same size, different
        fs::write(r.join("a/e1"), b"").unwrap();
        fs::write(r.join("b/e2"), b"").unwrap();

        let cancel = CancelToken::new();
        let progress = Progress::default();
        let ctx = JobCtx::new(&cancel, &progress);
        // Overlapping roots must not double count.
        let roots = vec![r.to_path_buf(), r.join("a")];
        let rep = find_duplicates(&roots, &DupOptions::default(), &ctx).unwrap();
        assert_eq!(rep.files_scanned, 9);
        assert_eq!(rep.groups.len(), 2, "{:?}", rep.groups);
        assert_eq!(rep.groups[0].files.len(), 3);
        assert_eq!(rep.groups[0].size, big.len() as u64);
        assert_eq!(rep.groups[0].wasted_bytes(), 2 * big.len() as u64);
        assert_eq!(rep.groups[1].files.len(), 2);
        // size stage: 4 big + 3 five-byte files; partial: mid.bin survives, other.txt not;
        // full: mid.bin eliminated.
        assert_eq!(rep.stage_candidates, [7, 6, 5]);

        let opts = DupOptions {
            include_empty: true,
            byte_compare: true,
            min_size: 1,
        };
        let rep2 = find_duplicates(&roots, &opts, &ctx).unwrap();
        assert_eq!(rep2.groups.len(), 3);
        assert!(
            rep2.groups
                .iter()
                .any(|g| g.size == 0 && g.files.len() == 2)
        );
        let min = DupOptions {
            min_size: 10,
            ..Default::default()
        };
        assert_eq!(find_duplicates(&roots, &min, &ctx).unwrap().groups.len(), 1);
        // Nothing was deleted.
        assert!(r.join("b/1-copy.bin").exists());
    }

    #[test]
    fn cancel_duplicates() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a"), b"x").unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let progress = Progress::default();
        let r = find_duplicates(
            &[d.path().to_path_buf()],
            &DupOptions::default(),
            &JobCtx::new(&cancel, &progress),
        );
        assert!(matches!(r, Err(CoreError::Cancelled)));
    }

    #[test]
    fn online_only_files_are_never_compared() {
        use crate::cloud::{clear_simulated_online_only, simulate_online_only};
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::write(r.join("a.bin"), b"same content").unwrap();
        fs::write(r.join("b.bin"), b"same content").unwrap();
        let cloud = r.join("b.bin");
        simulate_online_only(&cloud);
        let cancel = CancelToken::new();
        let progress = Progress::default();
        let rep = find_duplicates(
            &[r.to_path_buf()],
            &DupOptions::default(),
            &JobCtx::new(&cancel, &progress),
        )
        .unwrap();
        clear_simulated_online_only(&cloud);
        assert!(rep.groups.is_empty(), "{:?}", rep.groups);
        assert_eq!(rep.skipped_online_only, 1);
        assert_eq!(rep.files_scanned, 2);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    }

    #[test]
    fn empty_dirs() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("e1/e2/e3")).unwrap();
        fs::create_dir_all(r.join("full/e4")).unwrap();
        fs::write(r.join("full/f.txt"), b"x").unwrap();
        fs::create_dir_all(r.join("deep/x/y")).unwrap();
        fs::write(r.join("deep/x/y/f"), b"x").unwrap();
        fs::create_dir_all(r.join("deep/z")).unwrap();
        let cancel = CancelToken::new();
        let progress = Progress::default();
        let got = find_empty_dirs(&[r.to_path_buf()], &JobCtx::new(&cancel, &progress)).unwrap();
        assert_eq!(
            got,
            vec![
                r.join("deep").join("z"),
                r.join("e1"),
                r.join("full").join("e4")
            ]
        );
    }
}

#[cfg(test)]
mod par_tests {
    #[test]
    fn par_map_keeps_order_and_covers_all() {
        let items: Vec<usize> = (0..10_000).collect();
        let out = super::par_map(&items, 8, |x| x * 2);
        assert_eq!(out.len(), items.len());
        assert!(out.iter().enumerate().all(|(i, v)| *v == i * 2));
    }
}
