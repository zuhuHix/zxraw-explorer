//! Resumable, cancellable folder indexer.
//!
//! * Walks each enabled index root depth-first with `std::fs`, never descending into
//!   symlinks, junctions or other reparse points (they are recorded as `link` rows).
//! * Exclusions (folders, names, extensions) are honoured; excluded entries are not
//!   recorded, and previously indexed rows under them become offline at the end of a pass.
//! * File rows are upserted in batches (default 2,000) — each batch is one transaction
//!   that also stores the checkpoint (the stack of folders still to list), so after a
//!   crash or cancel the next run resumes where the last committed batch left off.
//! * When a pass completes, rows under the root that this pass did not see (and that
//!   were not refreshed by anyone else since the pass began) are marked `present = 0`.
//!   Folders that could not be read do not cause their contents to be marked missing.
//! * [`Indexer::reconcile_dir`] refreshes one folder (non-recursive) — use it after file
//!   operations or a filesystem-watcher event.
//!
//! Metadata extraction is not done here; see `Db::upsert_image_meta` /
//! `Db::upsert_video_meta` and `Db::files_needing_meta`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use forge_core::model::{EntryKind, ext_of_name};
use forge_jobs::{CancelToken, Progress};
use rusqlite::{Transaction, params};
use serde::Serialize;

use crate::error::{DbError, Result};
use crate::files::{
    NewFile, PreparedFile, VolumeCache, VolumeId, VolumeInfo, bulk_insert_fresh_tx,
    bulk_upsert_prepared_tx, entry_kind_from_str, mark_subtree_missing_tx, next_scan_id_tx,
    normalize_dir, subtree_bounds, system_time_ms, upsert_files_tx, upsert_volume_tx,
};
use crate::settings::{Exclusions, IndexRoot, ScanStatus};
use crate::{Db, now_ms, path_key, path_str};

pub const DEFAULT_BATCH: usize = 2_000;
/// Maximum present rows under a root for the lock-free in-memory diff fast path.
const MAX_DIFF_ROWS: usize = 500_000;
/// Maximum directories scanned in parallel per wave.
const PARALLEL_WAVE_DIRS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum IndexOutcome {
    Completed,
    Cancelled,
    /// The root folder could not be opened (e.g. drive disconnected). Its files were
    /// marked offline; annotations are kept.
    RootUnavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootReport {
    pub root_id: i64,
    pub root: PathBuf,
    pub outcome: IndexOutcome,
    /// Continued from a checkpoint of an earlier, unfinished run.
    pub resumed: bool,
    /// Entries upserted during this run.
    pub items: u64,
    /// Folders listed during this run.
    pub dirs: u64,
    pub errors: u64,
    /// Rows marked not present at the end of the pass.
    pub marked_missing: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct IndexReport {
    pub roots: Vec<RootReport>,
}

impl IndexReport {
    pub fn cancelled(&self) -> bool {
        self.roots
            .iter()
            .any(|r| r.outcome == IndexOutcome::Cancelled)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReconcileReport {
    pub upserted: u64,
    pub marked_missing: u64,
}

/// Information passed to the `on_batch` hook after each committed batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCommitted {
    pub root_id: i64,
    pub rows: usize,
    pub items_total: u64,
    pub pending_dirs: usize,
}

type VolumeResolver<'a> = Box<dyn Fn(&Path) -> Option<VolumeInfo> + Send + 'a>;
type BatchHook<'a> = Box<dyn FnMut(&BatchCommitted) + Send + 'a>;

pub struct Indexer<'a> {
    db: &'a Db,
    batch_size: usize,
    cancel: CancelToken,
    progress: Arc<Progress>,
    volume_resolver: Option<VolumeResolver<'a>>,
    on_batch: Option<BatchHook<'a>>,
    #[cfg(test)]
    fail_read_dirs: HashSet<PathBuf>,
    #[cfg(test)]
    fail_metadata_paths: HashSet<PathBuf>,
    #[cfg(test)]
    clock: Option<Box<dyn FnMut() -> i64 + Send + 'a>>,
}

impl<'a> Indexer<'a> {
    pub fn new(db: &'a Db) -> Self {
        Self {
            db,
            batch_size: DEFAULT_BATCH,
            cancel: CancelToken::new(),
            progress: Progress::new(),
            volume_resolver: None,
            on_batch: None,
            #[cfg(test)]
            fail_read_dirs: HashSet::new(),
            #[cfg(test)]
            fail_metadata_paths: HashSet::new(),
            #[cfg(test)]
            clock: None,
        }
    }

    pub fn batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    pub fn cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel = token;
        self
    }

    pub fn progress(mut self, progress: Arc<Progress>) -> Self {
        self.progress = progress;
        self
    }

    /// Supply volume identity (serial/label) for a root path, e.g. from forge-win.
    /// Without it, volumes are identified by their root (`E:\`).
    pub fn volume_resolver(mut self, f: impl Fn(&Path) -> Option<VolumeInfo> + Send + 'a) -> Self {
        self.volume_resolver = Some(Box::new(f));
        self
    }

    /// Called after every committed batch (progress UIs, tests).
    pub fn on_batch(mut self, f: impl FnMut(&BatchCommitted) + Send + 'a) -> Self {
        self.on_batch = Some(Box::new(f));
        self
    }

    pub fn progress_handle(&self) -> Arc<Progress> {
        self.progress.clone()
    }

    #[cfg(test)]
    fn fail_read_dir_for_test(mut self, path: &Path) -> Self {
        self.fail_read_dirs.insert(path.to_path_buf());
        self
    }

    #[cfg(test)]
    fn fail_metadata_for_test(mut self, path: &Path) -> Self {
        self.fail_metadata_paths.insert(path.to_path_buf());
        self
    }

    #[cfg(test)]
    fn clock_for_test(mut self, f: impl FnMut() -> i64 + Send + 'a) -> Self {
        self.clock = Some(Box::new(f));
        self
    }

    fn clock_ms(&mut self) -> i64 {
        #[cfg(test)]
        if let Some(f) = self.clock.as_mut() {
            return f();
        }
        now_ms()
    }

    fn has_test_faults(&self) -> bool {
        #[cfg(test)]
        {
            !self.fail_read_dirs.is_empty() || !self.fail_metadata_paths.is_empty()
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn read_dir(&self, dir: &Path) -> std::io::Result<fs::ReadDir> {
        #[cfg(test)]
        if self.fail_read_dirs.contains(dir) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected read_dir failure",
            ));
        }
        fs::read_dir(dir)
    }

    /// Metadata of an entry without following links, so a junction is judged as itself.
    fn entry_metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
        #[cfg(test)]
        if self.fail_metadata_paths.contains(path) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected metadata failure",
            ));
        }
        fs::symlink_metadata(path)
    }

    /// Mark rows under an entry as observed despite an enumeration error. When the entry's
    /// own metadata failed, include its row too because it may be an unreadable directory.
    fn mark_entries_seen(&self, path: &Path, scan_id: i64, include_self: bool) -> Result<()> {
        let path_s = path_str(path);
        let (lo, hi) = subtree_bounds(&path_s);
        self.db.with_conn(|c| {
            if include_self {
                c.execute(
                    "UPDATE files SET seen_scan = ?4
                     WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
                    params![path_s, lo, hi, scan_id],
                )?;
            } else {
                c.execute(
                    "UPDATE files SET seen_scan = ?3 WHERE path >= ?1 AND path < ?2",
                    params![lo, hi, scan_id],
                )?;
            }
            Ok(())
        })
    }

    fn volume_for(&self, path: &Path) -> Result<VolumeId> {
        let info = self
            .volume_resolver
            .as_ref()
            .and_then(|f| f(path))
            .unwrap_or_else(|| VolumeInfo::from_path_root(path));
        self.db.with_tx(|tx| upsert_volume_tx(tx, &info))
    }

    /// Index every enabled root. Stops at the first cancellation.
    pub fn run(&mut self) -> Result<IndexReport> {
        let mut report = IndexReport::default();
        for root in self.db.index_roots()?.into_iter().filter(|r| r.enabled) {
            let r = self.index_root_inner(&root)?;
            let cancelled = r.outcome == IndexOutcome::Cancelled;
            report.roots.push(r);
            if cancelled {
                break;
            }
        }
        Ok(report)
    }

    /// Index one root by id.
    pub fn index_root(&mut self, root_id: i64) -> Result<RootReport> {
        let root = self
            .db
            .index_roots()?
            .into_iter()
            .find(|r| r.id == root_id)
            .ok_or_else(|| DbError::NotFound(format!("index root {root_id}")))?;
        self.index_root_inner(&root)
    }

    fn index_root_inner(&mut self, root: &IndexRoot) -> Result<RootReport> {
        let root_s = normalize_dir(&path_str(&root.path));
        let root_path = PathBuf::from(&root_s);
        let mut report = RootReport {
            root_id: root.id,
            root: root_path.clone(),
            outcome: IndexOutcome::Completed,
            resumed: false,
            items: 0,
            dirs: 0,
            errors: 0,
            marked_missing: 0,
        };
        let exclusions = self.db.exclusions()?;

        // Root reachable?
        let root_md = match fs::symlink_metadata(&root_path) {
            Ok(md) if kind_of(&md) == EntryKind::Dir => md,
            Ok(_) => {
                return Err(DbError::Invalid(format!(
                    "index root {root_s} is not a folder"
                )));
            }
            Err(e) => {
                let msg = e.to_string();
                let now = now_ms();
                let n = self.db.with_tx(|tx| {
                    let n = mark_subtree_missing_tx(tx, &root_s, true)?;
                    tx.execute(
                        "INSERT INTO index_state(root_id, scan_id, status, started_at, updated_at, last_error)
                         VALUES (?1, ?2, 'unavailable', ?2, ?2, ?3)
                         ON CONFLICT(root_id) DO UPDATE SET status = CASE WHEN status = 'complete'
                             THEN 'unavailable' ELSE status END, updated_at = ?2, last_error = ?3",
                        params![root.id, now, msg],
                    )?;
                    Ok(n)
                })?;
                report.marked_missing = n;
                report.outcome = IndexOutcome::RootUnavailable(msg);
                return Ok(report);
            }
        };

        let volume = self.volume_for(&root_path)?;

        // Resume or start a pass.
        let state = self.db.index_state(root.id)?;
        // A resumed pass keeps its id: rows refreshed by others since it started still have
        // `indexed_at >= scan_id`, and the rows it already saw carry that id.
        let (mut scan_id, mut stack, resumed) = match state {
            Some(s) if s.is_resumable() => (s.scan_id, s.pending, true),
            _ => (0, vec![root_path.clone()], false),
        };
        report.resumed = resumed;
        let mut batch: Vec<NewFile> = Vec::with_capacity(self.batch_size.min(65_536));
        if resumed {
            self.db.with_conn(|c| {
                c.execute(
                    "UPDATE index_state SET status = 'running', updated_at = ?2 WHERE root_id = ?1",
                    params![root.id, now_ms()],
                )?;
                Ok(())
            })?;
        } else {
            // A fresh id above every earlier stamp, so the end sweep sees all older rows.
            let now = self.clock_ms();
            scan_id = self.db.with_tx(|tx| {
                let scan_id = next_scan_id_tx(tx, now)?;
                tx.execute(
                    "INSERT INTO index_state(root_id, scan_id, status, started_at, updated_at, pending,
                                             items_seen, errors, finished_at, last_error)
                     VALUES (?1, ?2, 'running', ?2, ?2, ?3, 0, 0, NULL, NULL)
                     ON CONFLICT(root_id) DO UPDATE SET scan_id = excluded.scan_id, status = 'running',
                         started_at = excluded.started_at, updated_at = excluded.updated_at,
                         pending = excluded.pending, items_seen = 0, errors = 0, finished_at = NULL,
                         last_error = NULL",
                    params![root.id, scan_id, pending_json(&stack)],
                )?;
                Ok(scan_id)
            })?;
            batch.push(new_file(&root_path, EntryKind::Dir, &root_md));
        }

        let mut last_error: Option<String> = None;

        // Fast paths when starting a non-resumed pass with normal batch size and no injected test faults.
        if !resumed && self.batch_size >= 500 && !self.has_test_faults() {
            let (lo, hi) = subtree_bounds(&root_s);
            let existing_in_root: usize = self.db.with_conn(|c| {
                let n: i64 = c.query_row(
                    "SELECT COUNT(*) FROM files
                     WHERE present = 1 AND (path = ?1 OR (path >= ?2 AND path < ?3))",
                    params![root_s, lo, hi],
                    |r| r.get(0),
                )?;
                Ok(n.max(0) as usize)
            })?;

            if existing_in_root == 0 {
                // Fresh-root fast path: parallel wave walk + PreparedFile off the DB lock.
                // If the entire `files` table is empty, temporarily drop secondary indexes &
                // triggers and bulk-rebuild them once at the end (RAII guard restores even on
                // cancel/error/panic).
                let table_empty: bool = self.db.with_conn(|c| {
                    let has_any: i64 =
                        c.query_row("SELECT EXISTS(SELECT 1 FROM files LIMIT 1)", [], |r| r.get(0))?;
                    Ok(has_any == 0)
                })?;
                let bulk_guard = if table_empty {
                    Some(BulkIndexGuard::enter(self.db)?)
                } else {
                    None
                };
                let flush_threshold = self.batch_size;
                let mut prep_batch: Vec<PreparedFile> = Vec::with_capacity(flush_threshold);
                // Convert initial root entry from `batch`.
                for f in batch.drain(..) {
                    prep_batch.push(prepared_from_new_file(f));
                }
                let mut bulk_state = FreshBulkState::new(table_empty);
                let res = self.run_parallel_fresh(
                    root.id,
                    &root_s,
                    scan_id,
                    volume,
                    &exclusions,
                    &mut stack,
                    &mut prep_batch,
                    flush_threshold,
                    &mut bulk_state,
                    bulk_guard.is_some(),
                    &mut report,
                    &mut last_error,
                );
                let finished_normally = match res {
                    Ok(completed) => {
                        if let Some(guard) = bulk_guard {
                            guard.finish()?;
                        }
                        completed
                    }
                    Err(e) => {
                        if let Some(guard) = bulk_guard {
                            let _ = guard.finish();
                        }
                        return Err(e);
                    }
                };
                if finished_normally && table_empty {
                    // Mark pass complete only AFTER dropped indexes have been recreated.
                    let direct_sole_writer = bulk_state.direct_insert && bulk_state.started;
                    let marked = self.db.with_tx(|tx| {
                        let n = if direct_sole_writer {
                            0
                        } else {
                            let (lo, hi) = subtree_bounds(&root_s);
                            tx.execute(
                                "UPDATE files SET present = 0
                                 WHERE present = 1 AND (path = ?1 OR (path >= ?2 AND path < ?3))
                                   AND seen_scan IS NOT ?4 AND indexed_at < ?4",
                                params![root_s, lo, hi, scan_id],
                            )? as u64
                        };
                        let now = now_ms();
                        tx.execute(
                            "UPDATE index_state SET status = 'complete', finished_at = ?2,
                                 updated_at = ?2, pending = '[]', last_error = ?3
                             WHERE root_id = ?1",
                            params![root.id, now, last_error.as_deref()],
                        )?;
                        tx.execute(
                            "UPDATE index_roots SET last_complete_at = ?2 WHERE id = ?1",
                            params![root.id, now],
                        )?;
                        Ok(n)
                    })?;
                    report.marked_missing = marked;
                    if direct_sole_writer {
                        bulk_state
                            .name_offsets
                            .push(bulk_state.name_buf.len() as u32);
                        self.db.refresh_name_index_after_bulk(
                            bulk_state.last_dv,
                            bulk_state.last_fgen,
                            bulk_state.name_buf,
                            bulk_state.name_offsets,
                            bulk_state.name_ids,
                        )?;
                    }
                }
                return Ok(report);
            } else if existing_in_root <= MAX_DIFF_ROWS {
                // Unchanged/incremental re-index fast path: load existing present rows once,
                // diff in parallel lock-free, write ONLY changed/new rows, and sweep unseen IDs.
                batch.clear();
                return self.run_parallel_diff(
                    root.id,
                    &root_s,
                    &root_path,
                    &root_md,
                    scan_id,
                    volume,
                    &exclusions,
                    existing_in_root,
                    &mut report,
                    &mut last_error,
                );
            }
        }

        let mut items_since_check = 0usize;

        while let Some(dir) = stack.pop() {
            let base_len = stack.len();
            if self.cancel.check().is_err() {
                stack.push(dir);
                self.flush(
                    root.id,
                    scan_id,
                    volume,
                    &mut batch,
                    &stack,
                    &mut report,
                    &last_error,
                    ScanStatus::Interrupted,
                )?;
                report.outcome = IndexOutcome::Cancelled;
                return Ok(report);
            }
            self.progress.set_current(path_str(&dir));
            let rd = match self.read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) => {
                    report.errors += 1;
                    self.progress.add_error();
                    last_error = Some(format!("{}: {e}", dir.display()));
                    tracing::debug!("index: cannot list {}: {e}", dir.display());
                    // Keep what we knew about this folder's contents: refresh their
                    // scan id so the end-of-pass sweep does not mark them missing.
                    self.mark_entries_seen(&dir, scan_id, false)?;
                    continue;
                }
            };
            report.dirs += 1;
            for de in rd {
                items_since_check += 1;
                if items_since_check >= 256 {
                    items_since_check = 0;
                    if self.cancel.check().is_err() {
                        // Re-list this folder on resume; its already-pushed subfolders are
                        // dropped from the checkpoint to avoid listing them twice.
                        let mut pending = stack[..base_len].to_vec();
                        pending.push(dir.clone());
                        self.flush(
                            root.id,
                            scan_id,
                            volume,
                            &mut batch,
                            &pending,
                            &mut report,
                            &last_error,
                            ScanStatus::Interrupted,
                        )?;
                        report.outcome = IndexOutcome::Cancelled;
                        return Ok(report);
                    }
                }
                let de = match de {
                    Ok(de) => de,
                    Err(e) => {
                        report.errors += 1;
                        self.progress.add_error();
                        last_error = Some(format!("{}: {e}", dir.display()));
                        // An iterator error has no usable entry path. Preserve this whole
                        // directory's known contents because enumeration was incomplete.
                        self.mark_entries_seen(&dir, scan_id, false)?;
                        continue;
                    }
                };
                let path = de.path();
                let name_lc = de.file_name().to_string_lossy().to_lowercase();
                if exclusions.excludes_name(&name_lc) {
                    continue;
                }
                let md = match self.entry_metadata(&path) {
                    Ok(md) => md,
                    Err(e) => {
                        report.errors += 1;
                        self.progress.add_error();
                        last_error = Some(format!("{}: {e}", path.display()));
                        // The row may represent a file or an unreadable directory; preserve
                        // its previous metadata and any descendants during the sweep.
                        self.mark_entries_seen(&path, scan_id, true)?;
                        continue;
                    }
                };
                let kind = kind_of(&md);
                match kind {
                    EntryKind::Dir => {
                        if exclusions.excludes_folder(&path_key(&path_str(&path))) {
                            continue;
                        }
                        // Cloud placeholder folders are listed: that fetches names, not contents.
                        stack.push(path.clone());
                    }
                    EntryKind::File | EntryKind::Link => {
                        let ext = forge_core::model::ext_of(&path);
                        if exclusions.excludes_ext(&ext) {
                            continue;
                        }
                    }
                }
                batch.push(new_file(&path, kind, &md));
                self.progress.add_items(1);
                if batch.len() >= self.batch_size {
                    let mut pending = stack[..base_len].to_vec();
                    pending.push(dir.clone());
                    self.flush(
                        root.id,
                        scan_id,
                        volume,
                        &mut batch,
                        &pending,
                        &mut report,
                        &last_error,
                        ScanStatus::Running,
                    )?;
                }
            }
            if batch.len() >= self.batch_size {
                self.flush(
                    root.id,
                    scan_id,
                    volume,
                    &mut batch,
                    &stack,
                    &mut report,
                    &last_error,
                    ScanStatus::Running,
                )?;
            }
        }
        self.flush(
            root.id,
            scan_id,
            volume,
            &mut batch,
            &[],
            &mut report,
            &last_error,
            ScanStatus::Running,
        )?;

        // Complete: sweep rows not seen in this pass.
        let marked = self.db.with_tx(|tx| {
            let (lo, hi) = subtree_bounds(&root_s);
            let n = tx.execute(
                "UPDATE files SET present = 0
                 WHERE present = 1 AND (path = ?1 OR (path >= ?2 AND path < ?3))
                   AND seen_scan IS NOT ?4 AND indexed_at < ?4",
                params![root_s, lo, hi, scan_id],
            )? as u64;
            let now = now_ms();
            tx.execute(
                "UPDATE index_state SET status = 'complete', finished_at = ?2, updated_at = ?2,
                     pending = '[]', last_error = ?3 WHERE root_id = ?1",
                params![root.id, now, last_error],
            )?;
            tx.execute(
                "UPDATE index_roots SET last_complete_at = ?2 WHERE id = ?1",
                params![root.id, now],
            )?;
            Ok(n)
        })?;
        report.marked_missing = marked;
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn flush(
        &mut self,
        root_id: i64,
        scan_id: i64,
        volume: VolumeId,
        batch: &mut Vec<NewFile>,
        pending: &[PathBuf],
        report: &mut RootReport,
        last_error: &Option<String>,
        status: ScanStatus,
    ) -> Result<()> {
        let rows = batch.len();
        let pending_s = pending_json(pending);
        let errors = report.errors as i64;
        self.db.with_files_tx(
            |tx| {
                if !batch.is_empty() {
                    upsert_files_tx(
                        tx,
                        batch,
                        Some(volume),
                        Some(scan_id),
                        &mut VolumeCache::new(),
                    )?;
                }
                write_checkpoint(
                    tx,
                    root_id,
                    &pending_s,
                    rows as i64,
                    errors,
                    last_error,
                    status,
                )
            },
            |_| rows > 0,
        )?;
        batch.clear();
        report.items += rows as u64;
        if let Some(hook) = self.on_batch.as_mut() {
            hook(&BatchCommitted {
                root_id,
                rows,
                items_total: report.items,
                pending_dirs: pending.len(),
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn flush_prepared_bulk(
        &mut self,
        root_id: i64,
        scan_id: i64,
        volume: VolumeId,
        batch: &mut Vec<PreparedFile>,
        pending_main: &[PathBuf],
        pending_extra: &[PathBuf],
        bulk_state: &mut FreshBulkState,
        report: &mut RootReport,
        last_error: &Option<String>,
        status: ScanStatus,
    ) -> Result<()> {
        if bulk_state.direct_insert && !batch.is_empty() {
            batch.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            batch.dedup_by(|a, b| a.path == b.path);
        }
        let rows = batch.len();
        let pending_count = pending_main.len() + pending_extra.len();
        let pending_s = pending_json_pair(pending_main, pending_extra);
        let errors = report.errors as i64;
        if rows > 0 || status != ScanStatus::Running || pending_count > 0 {
            let (used_direct, post_dv, post_fgen) = self.db.with_files_tx_versioned(
                |tx, pre_dv, pre_fgen| {
                    let mut direct_ok = bulk_state.direct_insert;
                    if !batch.is_empty() {
                        if direct_ok {
                            if !bulk_state.started {
                                direct_ok = tx.query_row(
                                    "SELECT NOT EXISTS(SELECT 1 FROM files LIMIT 1)",
                                    [],
                                    |r| r.get(0),
                                )?;
                            } else if pre_dv != bulk_state.last_dv
                                || pre_fgen != bulk_state.last_fgen
                            {
                                direct_ok = false;
                            }
                        }
                        if direct_ok {
                            tx.execute_batch("SAVEPOINT bulk_direct;")?;
                            let buf_len = bulk_state.name_buf.len();
                            let off_len = bulk_state.name_offsets.len();
                            let ids_len = bulk_state.name_ids.len();
                            match bulk_insert_fresh_tx(
                                tx,
                                batch,
                                volume,
                                scan_id,
                                bulk_state.next_id,
                                &mut bulk_state.name_buf,
                                &mut bulk_state.name_offsets,
                                &mut bulk_state.name_ids,
                            ) {
                                Ok(_) => {
                                    tx.execute_batch("RELEASE SAVEPOINT bulk_direct;")?;
                                }
                                Err(DbError::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
                                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                                {
                                    tx.execute_batch(
                                        "ROLLBACK TO SAVEPOINT bulk_direct; RELEASE SAVEPOINT bulk_direct;",
                                    )?;
                                    bulk_state.name_buf.truncate(buf_len);
                                    bulk_state.name_offsets.truncate(off_len);
                                    bulk_state.name_ids.truncate(ids_len);
                                    direct_ok = false;
                                    bulk_upsert_prepared_tx(tx, batch, volume, scan_id, false)?;
                                }
                                Err(e) => return Err(e),
                            }
                        } else {
                            bulk_upsert_prepared_tx(tx, batch, volume, scan_id, false)?;
                        }
                    }
                    write_checkpoint(
                        tx,
                        root_id,
                        &pending_s,
                        rows as i64,
                        errors,
                        last_error,
                        status,
                    )?;
                    Ok(direct_ok)
                },
                |_| rows > 0,
            )?;
            if rows > 0 {
                if used_direct {
                    bulk_state.started = true;
                    bulk_state.next_id += rows as i64;
                    bulk_state.last_dv = post_dv;
                    bulk_state.last_fgen = post_fgen;
                } else {
                    bulk_state.disable_direct();
                }
            }
        }
        batch.clear();
        report.items += rows as u64;
        if let Some(hook) = self.on_batch.as_mut() {
            hook(&BatchCommitted {
                root_id,
                rows,
                items_total: report.items,
                pending_dirs: pending_count,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_parallel_fresh(
        &mut self,
        root_id: i64,
        root_s: &str,
        scan_id: i64,
        volume: VolumeId,
        exclusions: &Exclusions,
        stack: &mut Vec<PathBuf>,
        prep_batch: &mut Vec<PreparedFile>,
        flush_threshold: usize,
        bulk_state: &mut FreshBulkState,
        defer_complete: bool,
        report: &mut RootReport,
        last_error: &mut Option<String>,
    ) -> Result<bool> {
        let threads = indexer_threads();
        let wave_cap = if self.on_batch.is_some() {
            threads.max(1)
        } else {
            PARALLEL_WAVE_DIRS / 2
        };
        while !stack.is_empty() {
            if self.cancel.check().is_err() {
                self.flush_prepared_bulk(
                    root_id,
                    scan_id,
                    volume,
                    prep_batch,
                    stack,
                    &[],
                    bulk_state,
                    report,
                    last_error,
                    ScanStatus::Interrupted,
                )?;
                report.outcome = IndexOutcome::Cancelled;
                return Ok(false);
            }
            let wave_len = stack.len().min(wave_cap);
            let split_at = stack.len() - wave_len;
            let wave: Vec<PathBuf> = stack.drain(split_at..).collect();
            if let Some(first) = wave.first() {
                self.progress.set_current(path_str(first));
            }
            let results =
                scan_dirs_parallel(&wave, exclusions, &self.cancel, None, volume, threads);
            for (idx, mut res) in results.into_iter().enumerate() {
                if res.cancelled || self.cancel.check().is_err() {
                    // Re-queue this directory and every unconsumed directory in the wave so
                    // resume lists them completely.
                    for dir in wave[idx..].iter().rev() {
                        stack.push(dir.clone());
                    }
                    self.flush_prepared_bulk(
                        root_id,
                        scan_id,
                        volume,
                        prep_batch,
                        stack,
                        &[],
                        bulk_state,
                        report,
                        last_error,
                        ScanStatus::Interrupted,
                    )?;
                    report.outcome = IndexOutcome::Cancelled;
                    return Ok(false);
                }
                if res.listed {
                    report.dirs += 1;
                }
                if res.errors > 0 {
                    report.errors += res.errors;
                    for _ in 0..res.errors {
                        self.progress.add_error();
                    }
                    if res.last_error.is_some() {
                        *last_error = res.last_error;
                    }
                }
                for (err_path, include_self) in res.error_paths {
                    self.mark_entries_seen(&err_path, scan_id, include_self)?;
                }
                if !res.rows.is_empty() {
                    self.progress.add_items(res.rows.len() as u64);
                    prep_batch.extend(res.rows);
                }
                if !res.subdirs.is_empty() {
                    // Push in reverse lexicographical order so `stack` pops dirs in ascending
                    // path order (keeps `UNIQUE(path)` B-tree inserts sequential across chunks).
                    res.subdirs.sort_unstable_by(|a, b| b.cmp(a));
                    stack.extend(res.subdirs);
                }
                if prep_batch.len() >= flush_threshold {
                    self.flush_prepared_bulk(
                        root_id,
                        scan_id,
                        volume,
                        prep_batch,
                        stack,
                        &wave[idx + 1..],
                        bulk_state,
                        report,
                        last_error,
                        ScanStatus::Running,
                    )?;
                }
            }
        }
        if self.cancel.check().is_err() {
            self.flush_prepared_bulk(
                root_id,
                scan_id,
                volume,
                prep_batch,
                &[],
                &[],
                bulk_state,
                report,
                last_error,
                ScanStatus::Interrupted,
            )?;
            report.outcome = IndexOutcome::Cancelled;
            return Ok(false);
        }
        self.flush_prepared_bulk(
            root_id,
            scan_id,
            volume,
            prep_batch,
            &[],
            &[],
            bulk_state,
            report,
            last_error,
            ScanStatus::Running,
        )?;

        if defer_complete {
            return Ok(true);
        }

        let marked = self.db.with_tx(|tx| {
            let n = if bulk_state.direct_insert && bulk_state.started {
                0
            } else {
                let (lo, hi) = subtree_bounds(root_s);
                tx.execute(
                    "UPDATE files SET present = 0
                     WHERE present = 1 AND (path = ?1 OR (path >= ?2 AND path < ?3))
                       AND seen_scan IS NOT ?4 AND indexed_at < ?4",
                    params![root_s, lo, hi, scan_id],
                )? as u64
            };
            let now = now_ms();
            tx.execute(
                "UPDATE index_state SET status = 'complete', finished_at = ?2, updated_at = ?2,
                     pending = '[]', last_error = ?3 WHERE root_id = ?1",
                params![root_id, now, last_error.as_deref()],
            )?;
            tx.execute(
                "UPDATE index_roots SET last_complete_at = ?2 WHERE id = ?1",
                params![root_id, now],
            )?;
            Ok(n)
        })?;
        report.marked_missing = marked;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_parallel_diff(
        &mut self,
        root_id: i64,
        root_s: &str,
        root_path: &Path,
        root_md: &fs::Metadata,
        scan_id: i64,
        volume: VolumeId,
        exclusions: &Exclusions,
        expected_rows: usize,
        report: &mut RootReport,
        last_error: &mut Option<String>,
    ) -> Result<RootReport> {
        let (lo, hi) = subtree_bounds(root_s);
        let existing: HashMap<String, ExistingRow> = self.db.with_conn(|c| {
            let mut st = c.prepare(
                "SELECT id, path, volume_id, kind, size, mtime, ctime FROM files
                 WHERE present = 1 AND (path = ?1 OR (path >= ?2 AND path < ?3))",
            )?;
            let mut map = HashMap::with_capacity(expected_rows);
            let mut rows = st.query(params![root_s, lo, hi])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let path: String = r.get(1)?;
                let volume_id: i64 = r.get(2)?;
                let kind = entry_kind_from_str(r.get_ref(3)?.as_str().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?);
                let size: i64 = r.get(4)?;
                let mtime: Option<i64> = r.get(5)?;
                let ctime: Option<i64> = r.get(6)?;
                #[cfg(windows)]
                let (key, row) = {
                    let key = path_key(&path);
                    (
                        key,
                        ExistingRow {
                            id,
                            exact_path: path,
                            volume_id,
                            kind,
                            size: size.max(0) as u64,
                            mtime,
                            ctime,
                            seen: AtomicBool::new(false),
                        },
                    )
                };
                #[cfg(not(windows))]
                let (key, row) = (
                    path,
                    ExistingRow {
                        id,
                        volume_id,
                        kind,
                        size: size.max(0) as u64,
                        mtime,
                        ctime,
                        seen: AtomicBool::new(false),
                    },
                );
                map.insert(key, row);
            }
            Ok(map)
        })?;

        // Keep `pending` empty in DB while running in diff mode so a hard crash never
        // resumes with un-stamped `seen_scan` rows; clean cancel stamps seen rows and saves
        // `pending` below.
        self.db.with_conn(|c| {
            c.execute(
                "UPDATE index_state SET pending = '[]' WHERE root_id = ?1",
                [root_id],
            )?;
            Ok(())
        })?;

        let mut changed: Vec<PreparedFile> = Vec::new();
        let mut pending_unchanged: u64 = 0;

        // Check root row itself against `existing`.
        let root_mtime = root_md.modified().ok().map(system_time_ms);
        let root_ctime = root_md.created().ok().map(system_time_ms);
        let root_key = path_key(root_s);
        let root_unchanged = existing.get(&root_key).is_some_and(|row| {
            row.seen.store(true, Ordering::Relaxed);
            row.matches(root_s, volume, EntryKind::Dir, 0, root_mtime, root_ctime)
        });
        if root_unchanged {
            pending_unchanged += 1;
        } else {
            let name = root_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root_s.to_string());
            let parent = root_path.parent().map(path_str).unwrap_or_default();
            changed.push(PreparedFile::new(
                root_s.to_string(),
                parent,
                name,
                EntryKind::Dir,
                0,
                root_mtime,
                root_ctime,
            ));
        }

        let threads = indexer_threads();
        if self.on_batch.is_none() {
            if self.cancel.is_cancelled() {
                self.cancel_diff_pass(
                    root_id,
                    scan_id,
                    volume,
                    &existing,
                    &mut changed,
                    pending_unchanged,
                    std::slice::from_ref(&root_path.to_path_buf()),
                    report,
                    last_error,
                )?;
                return Ok(report.clone());
            }
            self.progress.set_current(path_str(root_path));
            let walk = walk_tree_parallel(
                root_path,
                exclusions,
                &self.cancel,
                Some(&existing),
                volume,
                threads,
                &self.progress,
            );
            report.dirs += walk.dirs;
            report.errors += walk.errors;
            if walk.last_error.is_some() {
                *last_error = walk.last_error;
            }
            if !walk.error_paths.is_empty() {
                mark_existing_subtrees_seen(&existing, &walk.error_paths);
            }
            pending_unchanged += walk.unchanged;
            changed.extend(walk.rows);
            if walk.cancelled || self.cancel.is_cancelled() {
                self.cancel_diff_pass(
                    root_id,
                    scan_id,
                    volume,
                    &existing,
                    &mut changed,
                    pending_unchanged,
                    &walk.pending_dirs,
                    report,
                    last_error,
                )?;
                return Ok(report.clone());
            }
        } else {
            let mut stack = vec![root_path.to_path_buf()];
            let flush_threshold = self.batch_size;

            while !stack.is_empty() {
                if self.cancel.check().is_err() {
                    self.cancel_diff_pass(
                        root_id,
                        scan_id,
                        volume,
                        &existing,
                        &mut changed,
                        pending_unchanged,
                        &stack,
                        report,
                        last_error,
                    )?;
                    return Ok(report.clone());
                }
                let wave_len = stack.len().min(PARALLEL_WAVE_DIRS);
                let split_at = stack.len() - wave_len;
                let wave: Vec<PathBuf> = stack.drain(split_at..).collect();
                if let Some(first) = wave.first() {
                    self.progress.set_current(path_str(first));
                }
                let results = scan_dirs_parallel(
                    &wave,
                    exclusions,
                    &self.cancel,
                    Some(&existing),
                    volume,
                    threads,
                );
                let mut cancelled_in_wave = false;
                for (idx, res) in results.into_iter().enumerate() {
                    if res.cancelled {
                        cancelled_in_wave = true;
                    }
                    if res.listed {
                        report.dirs += 1;
                    }
                    if res.errors > 0 {
                        report.errors += res.errors;
                        for _ in 0..res.errors {
                            self.progress.add_error();
                        }
                        if res.last_error.is_some() {
                            *last_error = res.last_error;
                        }
                    }
                    if !res.error_paths.is_empty() {
                        mark_existing_subtrees_seen(&existing, &res.error_paths);
                    }
                    if res.cancelled {
                        stack.push(wave[idx].clone());
                        continue;
                    }
                    let discovered = res.unchanged + res.rows.len() as u64;
                    if discovered > 0 {
                        self.progress.add_items(discovered);
                    }
                    pending_unchanged += res.unchanged;
                    changed.extend(res.rows);
                    stack.extend(res.subdirs);
                }
                if cancelled_in_wave || self.cancel.check().is_err() {
                    self.cancel_diff_pass(
                        root_id,
                        scan_id,
                        volume,
                        &existing,
                        &mut changed,
                        pending_unchanged,
                        &stack,
                        report,
                        last_error,
                    )?;
                    return Ok(report.clone());
                }
                if changed.len() >= flush_threshold
                    || changed.len() as u64 + pending_unchanged >= self.batch_size as u64
                {
                    let total_delta = changed.len() as u64 + pending_unchanged;
                    if !changed.is_empty() {
                        self.db.with_files_tx(
                            |tx| bulk_upsert_prepared_tx(tx, &changed, volume, scan_id, false),
                            |_| true,
                        )?;
                        changed.clear();
                    }
                    report.items += total_delta;
                    pending_unchanged = 0;
                    if let Some(hook) = self.on_batch.as_mut() {
                        hook(&BatchCommitted {
                            root_id,
                            rows: total_delta as usize,
                            items_total: report.items,
                            pending_dirs: stack.len(),
                        });
                    }
                }
            }
        }

        // Flush any remaining deltas + mark unseen rows missing in one single transaction.
        let unseen_ids: Vec<i64> = existing
            .values()
            .filter(|row| !row.seen.load(Ordering::Relaxed))
            .map(|row| row.id)
            .collect();
        let final_delta = changed.len() as u64 + pending_unchanged;
        let had_changed = !changed.is_empty();
        let marked = self.db.with_files_tx(
            |tx| {
                if !changed.is_empty() {
                    bulk_upsert_prepared_tx(tx, &changed, volume, scan_id, false)?;
                }
                let mut marked = 0u64;
                if !unseen_ids.is_empty() {
                    let mut st = tx.prepare_cached(
                        "UPDATE files SET present = 0
                         WHERE id = ?1 AND present = 1 AND indexed_at < ?2",
                    )?;
                    for id in &unseen_ids {
                        marked += st.execute(params![id, scan_id])? as u64;
                    }
                }
                let now = now_ms();
                let total_items = (report.items + final_delta) as i64;
                tx.execute(
                    "UPDATE index_state SET status = 'complete', finished_at = ?2, updated_at = ?2,
                         items_seen = ?3, errors = ?4, pending = '[]', last_error = ?5
                     WHERE root_id = ?1",
                    params![
                        root_id,
                        now,
                        total_items,
                        report.errors as i64,
                        last_error.as_deref()
                    ],
                )?;
                tx.execute(
                    "UPDATE index_roots SET last_complete_at = ?2 WHERE id = ?1",
                    params![root_id, now],
                )?;
                Ok(marked)
            },
            |_| had_changed,
        )?;
        changed.clear();
        report.items += final_delta;
        report.marked_missing = marked;
        if final_delta > 0
            && let Some(hook) = self.on_batch.as_mut()
        {
            hook(&BatchCommitted {
                root_id,
                rows: final_delta as usize,
                items_total: report.items,
                pending_dirs: 0,
            });
        }
        Ok(report.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn cancel_diff_pass(
        &mut self,
        root_id: i64,
        scan_id: i64,
        volume: VolumeId,
        existing: &HashMap<String, ExistingRow>,
        changed: &mut Vec<PreparedFile>,
        pending_unchanged: u64,
        pending_dirs: &[PathBuf],
        report: &mut RootReport,
        last_error: &Option<String>,
    ) -> Result<()> {
        let seen_ids: Vec<i64> = existing
            .values()
            .filter(|r| r.seen.load(Ordering::Relaxed))
            .map(|r| r.id)
            .collect();
        let delta = changed.len() as u64 + pending_unchanged;
        let pending_s = pending_json(pending_dirs);
        let had_changed = !changed.is_empty();
        self.db.with_files_tx(
            |tx| {
                if !changed.is_empty() {
                    bulk_upsert_prepared_tx(tx, changed, volume, scan_id, false)?;
                }
                if !seen_ids.is_empty() {
                    let mut st =
                        tx.prepare_cached("UPDATE files SET seen_scan = ?1 WHERE id = ?2")?;
                    for id in &seen_ids {
                        st.execute(params![scan_id, id])?;
                    }
                }
                write_checkpoint(
                    tx,
                    root_id,
                    &pending_s,
                    delta as i64,
                    report.errors as i64,
                    last_error,
                    ScanStatus::Interrupted,
                )
            },
            |_| had_changed,
        )?;
        changed.clear();
        report.items += delta;
        report.outcome = IndexOutcome::Cancelled;
        Ok(())
    }

    /// Refresh one folder (non-recursive): upsert its current entries and mark rows for
    /// entries that disappeared (and everything below them) as not present. If the
    /// folder itself is gone, it and its subtree are marked missing.
    pub fn reconcile_dir(&self, dir: &Path) -> Result<ReconcileReport> {
        let dir_s = normalize_dir(&path_str(dir));
        let dir_path = PathBuf::from(&dir_s);
        let mut report = ReconcileReport::default();
        self.cancel.check()?;
        let md = match fs::symlink_metadata(&dir_path) {
            Ok(md) if kind_of(&md) == EntryKind::Dir => md,
            Ok(md) if kind_of(&md) == EntryKind::Link => {
                let volume = self.volume_for(&dir_path)?;
                let rows = [new_file(&dir_path, EntryKind::Link, &md)];
                self.db.with_files_tx(
                    |tx| {
                        upsert_files_tx(tx, &rows, Some(volume), None, &mut VolumeCache::new())?;
                        report.upserted = 1;
                        report.marked_missing = mark_subtree_missing_tx(tx, &dir_s, false)?;
                        Ok(())
                    },
                    |_| true,
                )?;
                return Ok(report);
            }
            _ => {
                report.marked_missing = self
                    .db
                    .with_tx(|tx| mark_subtree_missing_tx(tx, &dir_s, true))?;
                return Ok(report);
            }
        };
        let exclusions = self.db.exclusions()?;
        let mut rows = vec![new_file(&dir_path, EntryKind::Dir, &md)];
        self.cancel.check()?;
        let rd = self
            .read_dir(&dir_path)
            .map_err(|e| DbError::io(&dir_path, e))?;
        self.cancel.check()?;
        for de in rd {
            self.cancel.check()?;
            let de = de.map_err(|e| DbError::io(&dir_path, e))?;
            let path = de.path();
            let name_lc = de.file_name().to_string_lossy().to_lowercase();
            if exclusions.excludes_name(&name_lc) {
                continue;
            }
            let md = self
                .entry_metadata(&path)
                .map_err(|e| DbError::io(&path, e))?;
            let kind = kind_of(&md);
            let excluded = match kind {
                EntryKind::Dir => exclusions.excludes_folder(&path_key(&path_str(&path))),
                _ => exclusions.excludes_ext(&forge_core::model::ext_of(&path)),
            };
            if !excluded {
                rows.push(new_file(&path, kind, &md));
            }
        }
        let volume = self.volume_for(&dir_path)?;
        let listed: HashSet<String> = rows
            .iter()
            .map(|r| path_key(&path_str(&r.path)))
            .collect();
        self.db.with_files_tx(
            |tx| {
                upsert_files_tx(tx, &rows, Some(volume), None, &mut VolumeCache::new())?;
                report.upserted = rows.len() as u64;
                let gone: Vec<(String, String)> = {
                    let mut st = tx.prepare(
                        "SELECT path, kind FROM files WHERE parent_path = ?1 AND present = 1",
                    )?;
                    st.query_map([&dir_s], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .filter(|(p, _)| !listed.contains(&path_key(p)))
                    .collect()
                };
                for (p, kind) in gone {
                    report.marked_missing += if kind == "dir" {
                        mark_subtree_missing_tx(tx, &p, true)?
                    } else {
                        tx.execute(
                            "UPDATE files SET present = 0 WHERE path = ?1 AND present = 1",
                            [&p],
                        )? as u64
                    };
                }
                Ok(())
            },
            |_| !rows.is_empty(),
        )?;
        Ok(report)
    }
}

fn write_checkpoint(
    tx: &Transaction<'_>,
    root_id: i64,
    pending: &str,
    rows: i64,
    errors: i64,
    last_error: &Option<String>,
    status: ScanStatus,
) -> Result<()> {
    tx.execute(
        "UPDATE index_state SET pending = ?2, items_seen = items_seen + ?3, errors = ?4,
             last_error = COALESCE(?5, last_error), status = ?6, updated_at = ?7
         WHERE root_id = ?1",
        params![
            root_id,
            pending,
            rows,
            errors,
            last_error,
            status.as_str(),
            now_ms()
        ],
    )?;
    Ok(())
}

/// Tracks sole-writer bulk-insert state across checkpointed chunks on an initially empty
/// `files` table. Falls back cleanly to upsert if another connection or same-connection
/// writer touches `files` between chunks.
struct FreshBulkState {
    direct_insert: bool,
    started: bool,
    next_id: i64,
    last_dv: i64,
    last_fgen: u64,
    name_buf: Vec<u8>,
    name_offsets: Vec<u32>,
    name_ids: Vec<i64>,
}

impl FreshBulkState {
    fn new(table_empty: bool) -> Self {
        Self {
            direct_insert: table_empty,
            started: false,
            next_id: 1,
            last_dv: 0,
            last_fgen: 0,
            name_buf: Vec::new(),
            name_offsets: Vec::new(),
            name_ids: Vec::new(),
        }
    }

    fn disable_direct(&mut self) {
        self.direct_insert = false;
        self.name_buf.clear();
        self.name_buf.shrink_to_fit();
        self.name_offsets.clear();
        self.name_offsets.shrink_to_fit();
        self.name_ids.clear();
        self.name_ids.shrink_to_fit();
    }
}

fn pending_json(p: &[PathBuf]) -> String {
    let v: Vec<String> = p.iter().map(|x| path_str(x)).collect();
    serde_json::to_string(&v).unwrap_or_else(|_| "[]".into())
}

fn pending_json_pair(main: &[PathBuf], extra: &[PathBuf]) -> String {
    let mut v = Vec::with_capacity(main.len() + extra.len());
    v.extend(main.iter().map(|x| path_str(x)));
    v.extend(extra.iter().rev().map(|x| path_str(x)));
    serde_json::to_string(&v).unwrap_or_else(|_| "[]".into())
}

fn new_file(path: &Path, kind: EntryKind, md: &fs::Metadata) -> NewFile {
    NewFile {
        path: path.to_path_buf(),
        kind,
        size: if kind == EntryKind::File { md.len() } else { 0 },
        mtime: md.modified().ok().map(system_time_ms),
        ctime: md.created().ok().map(system_time_ms),
    }
}

/// Classify without following links. Any reparse point (symlink, junction, mount point,
/// cloud placeholder folder) counts as a link and is never descended into.
fn kind_of(md: &fs::Metadata) -> EntryKind {
    let ft = md.file_type();
    if ft.is_symlink() || is_reparse_point(md) {
        EntryKind::Link
    } else if ft.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::File
    }
}

#[cfg(windows)]
fn is_reparse_point(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_md: &fs::Metadata) -> bool {
    false
}

/// RAII guard that temporarily drops non-unique secondary indexes and triggers on `files`
/// during an empty-table bulk index, persisting the dropped DDL into `settings` inside the
/// same transaction so a crash/SIGKILL replays them automatically on next `Db::open`.
struct BulkIndexGuard<'a> {
    db: &'a Db,
    saved_ddl: Vec<String>,
    prev_autocheckpoint: i64,
    prev_cache_size: i64,
    restored: bool,
}

impl<'a> BulkIndexGuard<'a> {
    fn enter(db: &'a Db) -> Result<Self> {
        let (saved_ddl, prev_autocheckpoint, prev_cache_size) = db.with_conn(|c| {
            let prev: i64 = c.query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))?;
            let prev_cache: i64 = c.query_row("PRAGMA cache_size", [], |r| r.get(0))?;
            // Apply temporary PRAGMAs BEFORE dropping any index so an error here leaves the
            // schema untouched. If anything below fails, restore both PRAGMAs before returning.
            c.execute_batch("PRAGMA wal_autocheckpoint = 0; PRAGMA cache_size = -128000;")?;
            let drop_res: Result<Vec<String>> = (|| {
                let mut ddls: Vec<(String, String, String)> = Vec::new();
                {
                    let mut st = c.prepare(
                        "SELECT type, name, sql FROM sqlite_master
                         WHERE tbl_name = 'files' AND type IN ('index', 'trigger') AND sql IS NOT NULL",
                    )?;
                    let mut rows = st.query([])?;
                    while let Some(r) = rows.next()? {
                        ddls.push((r.get(0)?, r.get(1)?, r.get(2)?));
                    }
                }
                let mut saved = Vec::with_capacity(ddls.len());
                for (kind, _, sql) in &ddls {
                    if kind == "index" && sql.to_ascii_uppercase().contains("UNIQUE") {
                        continue;
                    }
                    saved.push(sql.clone());
                }
                let ddl_json = serde_json::to_string(&saved)?;
                let tx = c.transaction()?;
                if !saved.is_empty() {
                    tx.execute(
                        "INSERT OR REPLACE INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)",
                        params![crate::schema::DEFERRED_FILES_DDL_KEY, ddl_json, now_ms()],
                    )?;
                }
                for (kind, name, sql) in ddls {
                    if kind == "index" && sql.to_ascii_uppercase().contains("UNIQUE") {
                        continue;
                    }
                    let drop_kw = if kind == "index" { "INDEX" } else { "TRIGGER" };
                    tx.execute_batch(&format!("DROP {drop_kw} IF EXISTS \"{name}\";"))?;
                }
                tx.commit()?;
                Ok(saved)
            })();
            match drop_res {
                Ok(saved) => Ok((saved, prev, prev_cache)),
                Err(err) => {
                    let _ = c.execute_batch(&format!(
                        "PRAGMA wal_autocheckpoint = {prev}; PRAGMA cache_size = {prev_cache};"
                    ));
                    Err(err)
                }
            }
        })?;
        Ok(Self {
            db,
            saved_ddl,
            prev_autocheckpoint,
            prev_cache_size,
            restored: false,
        })
    }

    fn restore_inner(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        self.db.with_conn(|c| {
            let res: Result<()> = (|| {
                let tx = c.transaction()?;
                for sql in &self.saved_ddl {
                    tx.execute_batch(&crate::schema::idempotent_ddl(sql))?;
                }
                tx.execute(
                    "DELETE FROM settings WHERE key = ?1",
                    [crate::schema::DEFERRED_FILES_DDL_KEY],
                )?;
                tx.commit()?;
                Ok(())
            })();
            let pragma_res = c.execute_batch(&format!(
                "PRAGMA wal_autocheckpoint = {}; PRAGMA cache_size = {};",
                self.prev_autocheckpoint, self.prev_cache_size
            ));
            res?;
            pragma_res?;
            c.execute_batch("PRAGMA optimize;")?;
            Ok(())
        })
    }

    fn finish(mut self) -> Result<()> {
        self.restore_inner()
    }
}

impl Drop for BulkIndexGuard<'_> {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore_inner();
        }
    }
}

struct ExistingRow {
    id: i64,
    #[cfg(windows)]
    exact_path: String,
    volume_id: i64,
    kind: EntryKind,
    size: u64,
    mtime: Option<i64>,
    ctime: Option<i64>,
    seen: AtomicBool,
}

impl ExistingRow {
    #[inline]
    fn matches(
        &self,
        exact_path: &str,
        volume_id: i64,
        kind: EntryKind,
        size: u64,
        mtime: Option<i64>,
        ctime: Option<i64>,
    ) -> bool {
        #[cfg(windows)]
        if self.exact_path != exact_path {
            return false;
        }
        #[cfg(not(windows))]
        let _ = exact_path;
        self.volume_id == volume_id
            && self.kind == kind
            && self.size == size
            && self.mtime == mtime
            && self.ctime == ctime
    }
}

struct TreeWalkResult {
    dirs: u64,
    unchanged: u64,
    errors: u64,
    cancelled: bool,
    last_error: Option<String>,
    error_paths: Vec<(PathBuf, bool)>,
    rows: Vec<PreparedFile>,
    pending_dirs: Vec<PathBuf>,
}

/// Single-scope work-stealing parallel walk of `root` (spawns workers once for the entire
/// tree, avoiding per-wave thread-spawn overhead).
fn walk_tree_parallel(
    root: &Path,
    exclusions: &Exclusions,
    cancel: &CancelToken,
    existing: Option<&HashMap<String, ExistingRow>>,
    volume: VolumeId,
    threads: usize,
    progress: &Progress,
) -> TreeWalkResult {
    use parking_lot::{Condvar, Mutex};
    use std::collections::VecDeque;

    struct QueueState {
        queue: VecDeque<PathBuf>,
        active: usize,
        done: bool,
    }

    struct WorkerOut {
        dirs: u64,
        unchanged: u64,
        errors: u64,
        cancelled: bool,
        last_error: Option<String>,
        error_paths: Vec<(PathBuf, bool)>,
        rows: Vec<PreparedFile>,
        requeue: Vec<PathBuf>,
    }

    let state = Mutex::new(QueueState {
        queue: VecDeque::from([root.to_path_buf()]),
        active: 0,
        done: false,
    });
    let ready = Condvar::new();
    let n_threads = threads.max(1);

    let outputs: Vec<WorkerOut> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..n_threads)
            .map(|_| {
                s.spawn(|| {
                    let mut acc = WorkerOut {
                        dirs: 0,
                        unchanged: 0,
                        errors: 0,
                        cancelled: false,
                        last_error: None,
                        error_paths: Vec::new(),
                        rows: Vec::new(),
                        requeue: Vec::new(),
                    };
                    loop {
                        let dir = {
                            let mut st = state.lock();
                            loop {
                                if st.done || cancel.is_cancelled() {
                                    if cancel.is_cancelled() {
                                        acc.cancelled = true;
                                    }
                                    st.done = true;
                                    ready.notify_all();
                                    return acc;
                                }
                                if let Some(d) = st.queue.pop_back() {
                                    st.active += 1;
                                    break d;
                                }
                                if st.active == 0 {
                                    st.done = true;
                                    ready.notify_all();
                                    return acc;
                                }
                                ready.wait(&mut st);
                            }
                        };
                        let res = scan_one_dir(&dir, exclusions, cancel, existing, volume);
                        if res.listed {
                            acc.dirs += 1;
                        }
                        if res.errors > 0 {
                            acc.errors += res.errors;
                            for _ in 0..res.errors {
                                progress.add_error();
                            }
                            if res.last_error.is_some() {
                                acc.last_error = res.last_error;
                            }
                        }
                        acc.error_paths.extend(res.error_paths);
                        if res.cancelled {
                            acc.cancelled = true;
                            acc.requeue.push(dir);
                            let mut st = state.lock();
                            st.active -= 1;
                            st.done = true;
                            ready.notify_all();
                            return acc;
                        }
                        let discovered = res.unchanged + res.rows.len() as u64;
                        if discovered > 0 {
                            progress.add_items(discovered);
                        }
                        acc.unchanged += res.unchanged;
                        acc.rows.extend(res.rows);
                        let pushed = res.subdirs.len();
                        let mut st = state.lock();
                        st.active -= 1;
                        for sub in res.subdirs {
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
            .map(|h| h.join().expect("indexer walk worker panicked"))
            .collect()
    });

    let mut pending_dirs: Vec<PathBuf> = state.into_inner().queue.into_iter().collect();
    let total_rows: usize = outputs.iter().map(|o| o.rows.len()).sum();
    let mut rows = Vec::with_capacity(total_rows);
    let mut dirs = 0u64;
    let mut unchanged = 0u64;
    let mut errors = 0u64;
    let mut cancelled = false;
    let mut last_error = None;
    let mut error_paths = Vec::new();
    for out in outputs {
        dirs += out.dirs;
        unchanged += out.unchanged;
        errors += out.errors;
        cancelled |= out.cancelled;
        if out.last_error.is_some() {
            last_error = out.last_error;
        }
        error_paths.extend(out.error_paths);
        pending_dirs.extend(out.requeue);
        rows.extend(out.rows);
    }
    TreeWalkResult {
        dirs,
        unchanged,
        errors,
        cancelled,
        last_error,
        error_paths,
        rows,
        pending_dirs,
    }
}

/// Mark one or more error subtrees as seen in `existing` without O(errors * N) full-map scans:
/// sorts keys once and binary-searches each `[lo, hi)` prefix range.
fn mark_existing_subtrees_seen(
    existing: &HashMap<String, ExistingRow>,
    error_paths: &[(PathBuf, bool)],
) {
    if error_paths.is_empty() || existing.is_empty() {
        return;
    }
    let mut keys: Vec<&str> = existing.keys().map(String::as_str).collect();
    keys.sort_unstable();
    for (path, include_self) in error_paths {
        let path_s = path_str(path);
        if *include_self {
            let self_key = path_key(&path_s);
            if let Some(row) = existing.get(&self_key) {
                row.seen.store(true, Ordering::Relaxed);
            }
        }
        let (lo, _) = subtree_bounds(&path_s);
        let prefix = path_key(&lo);
        let start = keys.partition_point(|&k| k < prefix.as_str());
        for &k in &keys[start..] {
            if !k.starts_with(prefix.as_str()) {
                break;
            }
            if let Some(row) = existing.get(k) {
                row.seen.store(true, Ordering::Relaxed);
            }
        }
    }
}

fn prepared_from_new_file(f: NewFile) -> PreparedFile {
    let path = path_str(&f.path);
    let name = f
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let parent = f.path.parent().map(path_str).unwrap_or_default();
    PreparedFile::new(path, parent, name, f.kind, f.size, f.mtime, f.ctime)
}

fn indexer_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
}

struct DirScanResult {
    listed: bool,
    cancelled: bool,
    subdirs: Vec<PathBuf>,
    rows: Vec<PreparedFile>,
    unchanged: u64,
    errors: u64,
    last_error: Option<String>,
    error_paths: Vec<(PathBuf, bool)>,
}

fn scan_dirs_parallel(
    dirs: &[PathBuf],
    exclusions: &Exclusions,
    cancel: &CancelToken,
    existing: Option<&HashMap<String, ExistingRow>>,
    volume: VolumeId,
    threads: usize,
) -> Vec<DirScanResult> {
    if dirs.len() <= 1 || threads <= 1 {
        return dirs
            .iter()
            .map(|d| scan_one_dir(d, exclusions, cancel, existing, volume))
            .collect();
    }
    use std::sync::atomic::AtomicUsize;
    let next = AtomicUsize::new(0);
    let n_threads = threads.min(dirs.len());
    let mut out: Vec<Option<DirScanResult>> = (0..dirs.len()).map(|_| None).collect();
    let chunks: Vec<Vec<(usize, DirScanResult)>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..n_threads)
            .map(|_| {
                s.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(dir) = dirs.get(i) else { break };
                        let r = scan_one_dir(dir, exclusions, cancel, existing, volume);
                        local.push((i, r));
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("indexer scan worker panicked"))
            .collect()
    });
    for (i, r) in chunks.into_iter().flatten() {
        out[i] = Some(r);
    }
    out.into_iter()
        .map(|r| r.expect("every dir scanned"))
        .collect()
}

#[cfg(target_os = "linux")]
fn timespec_to_ms(sec: i64, nsec: i64) -> i64 {
    let nsec = nsec.clamp(0, 999_999_999);
    let base = sec.saturating_mul(1_000).saturating_add(nsec / 1_000_000);
    // Match `system_time_ms` truncation toward zero for pre-1970 timestamps.
    if sec < 0 && nsec % 1_000_000 != 0 {
        base.saturating_add(1)
    } else {
        base
    }
}

#[cfg(target_os = "linux")]
fn statx_ts_ms(ts: rustix::fs::StatxTimestamp) -> i64 {
    timespec_to_ms(ts.tv_sec, i64::from(ts.tv_nsec))
}

#[cfg(target_os = "linux")]
fn scan_one_dir(
    dir: &Path,
    exclusions: &Exclusions,
    cancel: &CancelToken,
    existing: Option<&HashMap<String, ExistingRow>>,
    volume: VolumeId,
) -> DirScanResult {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, StatxFlags, open, statat, statx};
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let mut out = DirScanResult {
        listed: false,
        cancelled: false,
        subdirs: Vec::new(),
        rows: Vec::new(),
        unchanged: 0,
        errors: 0,
        last_error: None,
        error_paths: Vec::new(),
    };
    if cancel.is_cancelled() {
        out.cancelled = true;
        return out;
    }

    let dir_fd = match open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let io_err = std::io::Error::from_raw_os_error(e.raw_os_error());
            out.errors += 1;
            out.last_error = Some(format!("{}: {io_err}", dir.display()));
            out.error_paths.push((dir.to_path_buf(), false));
            return out;
        }
    };
    let stat_fd = match rustix::io::dup(&dir_fd) {
        Ok(fd) => fd,
        Err(e) => {
            let io_err = std::io::Error::from_raw_os_error(e.raw_os_error());
            out.errors += 1;
            out.last_error = Some(format!("{}: {io_err}", dir.display()));
            out.error_paths.push((dir.to_path_buf(), false));
            return out;
        }
    };
    let mut rd = match Dir::new(dir_fd) {
        Ok(rd) => rd,
        Err(e) => {
            let io_err = std::io::Error::from_raw_os_error(e.raw_os_error());
            out.errors += 1;
            out.last_error = Some(format!("{}: {io_err}", dir.display()));
            out.error_paths.push((dir.to_path_buf(), false));
            return out;
        }
    };
    out.listed = true;

    let parent_s = path_str(dir);
    let mut path_buf = String::with_capacity(parent_s.len() + 64);
    path_buf.push_str(&parent_s);
    if !path_buf.ends_with('/') {
        path_buf.push('/');
    }
    let prefix_len = path_buf.len();

    let mut raw_prefix = dir.as_os_str().as_bytes().to_vec();
    if !raw_prefix.ends_with(b"/") {
        raw_prefix.push(b'/');
    }

    let has_name_excl = !exclusions.names.is_empty();
    let has_folder_excl = !exclusions.folders.is_empty();
    let has_ext_excl = !exclusions.exts.is_empty();
    let mut use_statx = true;
    let mut seen = 0usize;

    const REQUIRED: StatxFlags = StatxFlags::TYPE.union(StatxFlags::SIZE);
    const MASK: StatxFlags = REQUIRED
        .union(StatxFlags::MTIME)
        .union(StatxFlags::BTIME);

    let statat_meta = |raw_name: &std::ffi::CStr| {
        statat(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW).map(|st| {
            let ft = FileType::from_raw_mode(st.st_mode);
            let kind = match ft {
                FileType::Symlink => EntryKind::Link,
                FileType::Directory => EntryKind::Dir,
                _ => EntryKind::File,
            };
            let size = if kind == EntryKind::File {
                st.st_size.max(0) as u64
            } else {
                0
            };
            let mtime = Some(timespec_to_ms(st.st_mtime as i64, st.st_mtime_nsec as i64));
            (kind, size, mtime, None)
        })
    };

    while let Some(item) = rd.next() {
        seen += 1;
        if seen.is_multiple_of(256) && cancel.is_cancelled() {
            out.cancelled = true;
            return out;
        }
        let de = match item {
            Ok(d) => d,
            Err(e) => {
                let io_err = std::io::Error::from_raw_os_error(e.raw_os_error());
                out.errors += 1;
                out.last_error = Some(format!("{}: {io_err}", dir.display()));
                out.error_paths.push((dir.to_path_buf(), false));
                continue;
            }
        };
        let raw_name = de.file_name();
        let bytes = raw_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name_cow = String::from_utf8_lossy(bytes);
        let name_str = name_cow.as_ref();
        if has_name_excl {
            let name_lc = if name_str.is_ascii() {
                name_str.to_ascii_lowercase()
            } else {
                name_str.to_lowercase()
            };
            if exclusions.excludes_name(&name_lc) {
                continue;
            }
        }
        path_buf.truncate(prefix_len);
        path_buf.push_str(name_str);

        let make_raw_path = || {
            let mut full = Vec::with_capacity(raw_prefix.len() + bytes.len());
            full.extend_from_slice(&raw_prefix);
            full.extend_from_slice(bytes);
            PathBuf::from(OsString::from_vec(full))
        };

        let meta_res = if use_statx {
            match statx(&stat_fd, raw_name, AtFlags::SYMLINK_NOFOLLOW, MASK) {
                Ok(stx) if stx.stx_mask & REQUIRED.bits() == REQUIRED.bits() => {
                    let ft = FileType::from_raw_mode(u32::from(stx.stx_mode));
                    let kind = match ft {
                        FileType::Symlink => EntryKind::Link,
                        FileType::Directory => EntryKind::Dir,
                        _ => EntryKind::File,
                    };
                    let size = if kind == EntryKind::File {
                        stx.stx_size
                    } else {
                        0
                    };
                    let mtime = if stx.stx_mask & StatxFlags::MTIME.bits() != 0 {
                        Some(statx_ts_ms(stx.stx_mtime))
                    } else {
                        None
                    };
                    let ctime = if stx.stx_mask & StatxFlags::BTIME.bits() != 0 {
                        Some(statx_ts_ms(stx.stx_btime))
                    } else {
                        None
                    };
                    Ok((kind, size, mtime, ctime))
                }
                Ok(_) => statat_meta(raw_name),
                Err(e)
                    if matches!(
                        e,
                        rustix::io::Errno::NOSYS
                            | rustix::io::Errno::PERM
                            | rustix::io::Errno::OPNOTSUPP
                    ) =>
                {
                    use_statx = false;
                    statat_meta(raw_name)
                }
                Err(e) => Err(e),
            }
        } else {
            statat_meta(raw_name)
        };

        let (kind, size, mtime, ctime) = match meta_res {
            Ok(v) => v,
            Err(e) => {
                let io_err = std::io::Error::from_raw_os_error(e.raw_os_error());
                out.errors += 1;
                out.last_error = Some(format!("{path_buf}: {io_err}"));
                out.error_paths.push((make_raw_path(), true));
                continue;
            }
        };

        match kind {
            EntryKind::Dir => {
                if has_folder_excl && exclusions.excludes_folder(&path_buf) {
                    continue;
                }
                out.subdirs.push(make_raw_path());
            }
            EntryKind::File | EntryKind::Link => {
                if has_ext_excl {
                    let ext = ext_of_name(name_str);
                    if exclusions.excludes_ext(&ext) {
                        continue;
                    }
                }
            }
        }

        if let Some(map) = existing {
            if let Some(row) = map.get(path_buf.as_str()) {
                row.seen.store(true, Ordering::Relaxed);
                if row.matches(&path_buf, volume, kind, size, mtime, ctime) {
                    out.unchanged += 1;
                    continue;
                }
            }
        }

        out.rows.push(PreparedFile::new(
            path_buf.clone(),
            parent_s.clone(),
            name_str.to_owned(),
            kind,
            size,
            mtime,
            ctime,
        ));
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn scan_one_dir(
    dir: &Path,
    exclusions: &Exclusions,
    cancel: &CancelToken,
    existing: Option<&HashMap<String, ExistingRow>>,
    volume: VolumeId,
) -> DirScanResult {
    let mut out = DirScanResult {
        listed: false,
        cancelled: false,
        subdirs: Vec::new(),
        rows: Vec::new(),
        unchanged: 0,
        errors: 0,
        last_error: None,
        error_paths: Vec::new(),
    };
    if cancel.is_cancelled() {
        out.cancelled = true;
        return out;
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            out.errors += 1;
            out.last_error = Some(format!("{}: {e}", dir.display()));
            out.error_paths.push((dir.to_path_buf(), false));
            return out;
        }
    };
    out.listed = true;
    let parent_s = path_str(dir);
    let has_name_excl = !exclusions.names.is_empty();
    let has_folder_excl = !exclusions.folders.is_empty();
    let has_ext_excl = !exclusions.exts.is_empty();
    let mut seen = 0usize;

    for de in rd {
        seen += 1;
        if seen.is_multiple_of(256) && cancel.is_cancelled() {
            out.cancelled = true;
            return out;
        }
        let de = match de {
            Ok(d) => d,
            Err(e) => {
                out.errors += 1;
                out.last_error = Some(format!("{}: {e}", dir.display()));
                out.error_paths.push((dir.to_path_buf(), false));
                continue;
            }
        };
        let path = de.path();
        let name = de.file_name().to_string_lossy().into_owned();
        if has_name_excl {
            let name_lc = if name.is_ascii() {
                name.to_ascii_lowercase()
            } else {
                name.to_lowercase()
            };
            if exclusions.excludes_name(&name_lc) {
                continue;
            }
        }
        // `DirEntry::metadata` uses FindFirstFile data on Windows (no extra syscall) and lstat on Unix.
        let md = match de.metadata() {
            Ok(m) => m,
            Err(e) => {
                out.errors += 1;
                out.last_error = Some(format!("{}: {e}", path.display()));
                out.error_paths.push((path, true));
                continue;
            }
        };
        let kind = kind_of(&md);
        let full_s = path_str(&path);
        match kind {
            EntryKind::Dir => {
                if has_folder_excl && exclusions.excludes_folder(&path_key(&full_s)) {
                    continue;
                }
                out.subdirs.push(path);
            }
            EntryKind::File | EntryKind::Link => {
                if has_ext_excl {
                    let ext = ext_of_name(&name);
                    if exclusions.excludes_ext(&ext) {
                        continue;
                    }
                }
            }
        }
        let size = if kind == EntryKind::File { md.len() } else { 0 };
        let mtime = md.modified().ok().map(system_time_ms);
        let ctime = md.created().ok().map(system_time_ms);
        if let Some(map) = existing {
            let key = path_key(&full_s);
            if let Some(row) = map.get(&key) {
                row.seen.store(true, Ordering::Relaxed);
                if row.matches(&full_s, volume, kind, size, mtime, ctime) {
                    out.unchanged += 1;
                    continue;
                }
            }
        }
        out.rows.push(PreparedFile::new(
            full_s,
            parent_s.clone(),
            name,
            kind,
            size,
            mtime,
            ctime,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed_tree() -> (tempfile::TempDir, Db, i64, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let dir = root.join("sub");
        let file = dir.join("keep.jpg");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, b"present").unwrap();

        let db = Db::open_in_memory().unwrap();
        let root_id = db.add_index_root(&root).unwrap();
        let initial = Indexer::new(&db).index_root(root_id).unwrap();
        assert_eq!(initial.marked_missing, 0);
        (tmp, db, root_id, root, dir, file)
    }

    fn scan_id(db: &Db, root_id: i64) -> i64 {
        db.index_state(root_id).unwrap().unwrap().scan_id
    }

    fn present(db: &Db, path: &Path) -> bool {
        db.with_conn(|c| {
            Ok(c.query_row(
                "SELECT present FROM files WHERE path = ?1",
                params![path_str(path)],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .unwrap()
    }

    #[test]
    fn pass_started_in_the_same_millisecond_still_sweeps_newly_excluded_rows() {
        let (_tmp, db, root_id, _root, dir, file) = indexed_tree();
        // The previous pass ran, and wrote its rows, in the very millisecond the next pass
        // starts: same indexed_at, and that clock value as its scan id.
        let t = now_ms() + 60_000;
        db.with_conn(|c| {
            c.execute_batch(&format!(
                "UPDATE files SET indexed_at = {t}, seen_scan = {t};
                 UPDATE index_state SET scan_id = {t};
                 UPDATE index_clock SET value = {t};"
            ))?;
            Ok(())
        })
        .unwrap();
        db.add_exclusion(crate::ExclusionKind::Name, "sub").unwrap();
        let report = Indexer::new(&db)
            .clock_for_test(move || t)
            .index_root(root_id)
            .unwrap();
        assert_eq!(report.marked_missing, 2); // sub + its file
        assert!(!present(&db, &dir) && !present(&db, &file));
        assert_eq!(scan_id(&db, root_id), t + 1);
    }

    #[test]
    fn clock_set_back_between_passes_still_sweeps_newly_excluded_rows() {
        let (_tmp, db, root_id, _root, dir, file) = indexed_tree();
        let first = scan_id(&db, root_id);
        db.add_exclusion(crate::ExclusionKind::Name, "sub").unwrap();
        // The wall clock now reads far earlier than the first pass.
        let report = Indexer::new(&db)
            .clock_for_test(|| 1_000)
            .index_root(root_id)
            .unwrap();
        assert_eq!(report.outcome, IndexOutcome::Completed);
        assert_eq!(report.marked_missing, 2);
        assert!(!present(&db, &dir) && !present(&db, &file));
        assert!(scan_id(&db, root_id) > first);
    }

    #[test]
    fn frozen_clock_does_not_hang_and_ids_keep_increasing() {
        let (_tmp, db, root_id, root, _dir, _file) = indexed_tree();
        let mut last = scan_id(&db, root_id);
        for n in 0..3 {
            fs::write(root.join(format!("new{n}.jpg")), b"x").unwrap();
            let report = Indexer::new(&db)
                .clock_for_test(|| 42)
                .index_root(root_id)
                .unwrap();
            assert_eq!(report.outcome, IndexOutcome::Completed);
            assert_eq!(report.marked_missing, 0);
            let id = scan_id(&db, root_id);
            assert!(id > last, "pass {n}: {id} <= {last}");
            last = id;
        }
    }

    #[test]
    fn reconcile_during_a_pass_survives_a_clock_set_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        for d in 0..4 {
            let dir = root.join(format!("d{d}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..5 {
                fs::write(dir.join(format!("f{f}.jpg")), b"x").unwrap();
            }
        }
        let db = Db::open_in_memory().unwrap();
        let root_id = db.add_index_root(&root).unwrap();
        // Earlier stamps are an hour ahead of the wall clock, as after a clock set back.
        db.with_conn(|c| {
            c.execute(
                "UPDATE index_clock SET value = ?1",
                params![now_ms() + 3_600_000],
            )?;
            Ok(())
        })
        .unwrap();
        let token = CancelToken::new();
        let t2 = token.clone();
        let rep = Indexer::new(&db)
            .batch_size(3)
            .cancel_token(token)
            .on_batch(move |_| t2.cancel())
            .index_root(root_id)
            .unwrap();
        assert_eq!(rep.outcome, IndexOutcome::Cancelled);
        // A watcher refreshes every folder while the pass is paused.
        let mut late = Vec::new();
        for d in 0..4 {
            let dir = root.join(format!("d{d}"));
            let p = dir.join("late.jpg");
            fs::write(&p, b"x").unwrap();
            Indexer::new(&db).reconcile_dir(&dir).unwrap();
            late.push(p);
        }
        let rep = Indexer::new(&db).index_root(root_id).unwrap();
        assert!(rep.resumed);
        assert_eq!(rep.marked_missing, 0);
        assert!(late.iter().all(|p| present(&db, p)));
    }

    #[test]
    fn checkpoint_from_an_older_build_restarts_and_sweeps_excluded_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let dir = root.join("sub");
        let file = dir.join("keep.jpg");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, b"present").unwrap();
        fs::write(root.join("other.jpg"), b"x").unwrap();
        let db_path = tmp.path().join("forge.db");
        let root_id;
        {
            let db = Db::open(&db_path).unwrap();
            root_id = db.add_index_root(&root).unwrap();
            Indexer::new(&db).index_root(root_id).unwrap();
            // Rewind to a schema-v2 database holding an interrupted checkpoint whose id
            // equals the earlier rows' indexed_at, which the interrupted pass already saw.
            let t = now_ms();
            db.with_conn(|c| {
                c.execute_batch(&format!(
                    "UPDATE files SET indexed_at = {t}, seen_scan = {t};
                     UPDATE index_state SET scan_id = {t}, status = 'interrupted',
                         finished_at = NULL;
                     DROP TABLE index_clock;
                     DELETE FROM schema_migrations WHERE version >= 3;"
                ))?;
                c.execute(
                    "UPDATE index_state SET pending = ?1",
                    params![pending_json(std::slice::from_ref(&root))],
                )?;
                Ok(())
            })
            .unwrap();
            assert!(db.index_state(root_id).unwrap().unwrap().is_resumable());
        }
        let db = Db::open(&db_path).unwrap();
        assert!(!db.index_state(root_id).unwrap().unwrap().is_resumable());
        db.add_exclusion(crate::ExclusionKind::Name, "sub").unwrap();
        let report = Indexer::new(&db).index_root(root_id).unwrap();
        assert!(!report.resumed);
        assert_eq!(report.marked_missing, 2);
        assert!(!present(&db, &dir) && !present(&db, &file));
        assert!(present(&db, &root.join("other.jpg")));
    }

    #[test]
    fn metadata_error_does_not_mark_existing_file_missing_in_full_scan() {
        let (_tmp, db, root_id, _root, _dir, file) = indexed_tree();

        let report = Indexer::new(&db)
            .fail_metadata_for_test(&file)
            .index_root(root_id)
            .unwrap();

        assert_eq!(report.errors, 1);
        assert_eq!(report.marked_missing, 0);
        assert!(db.file_by_path(&file).unwrap().unwrap().present);
    }

    #[test]
    fn metadata_error_does_not_mark_existing_file_missing_in_reconcile() {
        let (_tmp, db, _root_id, _root, dir, file) = indexed_tree();

        let result = Indexer::new(&db)
            .fail_metadata_for_test(&file)
            .reconcile_dir(&dir);

        assert!(result.is_err());
        assert!(db.file_by_path(&file).unwrap().unwrap().present);
    }

    #[test]
    fn unreadable_directory_preserves_its_existing_subtree() {
        let (_tmp, db, root_id, _root, dir, file) = indexed_tree();

        let report = Indexer::new(&db)
            .fail_read_dir_for_test(&dir)
            .index_root(root_id)
            .unwrap();

        assert_eq!(report.errors, 1);
        assert_eq!(report.marked_missing, 0);
        assert!(db.file_by_path(&dir).unwrap().unwrap().present);
        assert!(db.file_by_path(&file).unwrap().unwrap().present);
    }

    #[cfg(unix)]
    #[test]
    fn fresh_bulk_index_handles_case_differing_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("case_root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("Foo.txt"), b"upper").unwrap();
        fs::write(root.join("foo.txt"), b"lower").unwrap();
        fs::write(root.join("sub/Bar.txt"), b"upper2").unwrap();
        fs::write(root.join("sub/bar.txt"), b"lower2").unwrap();

        // Use default batch_size (>= 500) so both runs enter `run_parallel_fresh` ->
        // `flush_prepared_bulk` -> `bulk_insert_fresh_tx`.
        let db = Db::open_in_memory().unwrap();
        let root_id = db.add_index_root(&root).unwrap();
        let report = Indexer::new(&db).index_root(root_id).unwrap();
        assert_eq!(report.outcome, IndexOutcome::Completed);
        assert!(
            db.name_index.lock().valid,
            "fresh bulk direct path should populate NameIndex directly on COLLATE BINARY"
        );
        assert!(db.file_by_path(&root.join("Foo.txt")).unwrap().is_some());
        assert!(db.file_by_path(&root.join("foo.txt")).unwrap().is_some());
        assert!(db.file_by_path(&root.join("sub/Bar.txt")).unwrap().is_some());
        assert!(db.file_by_path(&root.join("sub/bar.txt")).unwrap().is_some());

        let opts = crate::SearchOptions::default();
        assert_eq!(db.search_str("name:foo.txt", &opts).unwrap().len(), 2);
        assert_eq!(db.search_str("name:bar.txt", &opts).unwrap().len(), 2);

        // Also exercise the SAVEPOINT ConstraintViolation fallback directly when a table's
        // `UNIQUE(path)` uses `COLLATE NOCASE` and sees `Foo.txt` + `foo.txt` in one chunk.
        let nocase_db = Db::open_in_memory().unwrap();
        nocase_db
            .with_conn(|c| {
                let sql: String = c.query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'files'",
                    [],
                    |r| r.get(0),
                )?;
                let nocase_sql = sql.replace("COLLATE BINARY", "COLLATE NOCASE");
                c.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE files;")?;
                c.execute_batch(&nocase_sql)?;
                c.execute_batch("PRAGMA foreign_keys = ON;")?;
                Ok(())
            })
            .unwrap();
        let nocase_root_id = nocase_db.add_index_root(&root).unwrap();
        let nocase_report = Indexer::new(&nocase_db).index_root(nocase_root_id).unwrap();
        assert_eq!(nocase_report.outcome, IndexOutcome::Completed);
        assert!(
            !nocase_db.name_index.lock().valid,
            "ConstraintViolation in SAVEPOINT bulk_direct must disable direct mode and fall back"
        );
        assert_eq!(
            nocase_db.search_str("name:foo.txt", &opts).unwrap().len(),
            1
        );
        assert_eq!(
            nocase_db.search_str("name:bar.txt", &opts).unwrap().len(),
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn reconcile_records_junction_without_enumerating_target() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let target = temp.path().join("target");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&target).unwrap();
        let target_file = target.join("keep.jpg");
        fs::write(&target_file, b"outside root").unwrap();
        let junction = root.join("junction");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .is_ok_and(|output| output.status.success());
        if !made {
            eprintln!("mklink unavailable; skipping");
            return;
        }

        let db = Db::open_in_memory().unwrap();
        let root_id = db.add_index_root(&root).unwrap();
        Indexer::new(&db).index_root(root_id).unwrap();
        assert_eq!(
            db.file_by_path(&junction).unwrap().unwrap().kind,
            EntryKind::Link
        );
        assert!(db.file_by_path(&target_file).unwrap().is_none());

        Indexer::new(&db).reconcile_dir(&junction).unwrap();
        assert_eq!(
            db.file_by_path(&junction).unwrap().unwrap().kind,
            EntryKind::Link
        );
        assert!(db.file_by_path(&target_file).unwrap().is_none());
    }
}
