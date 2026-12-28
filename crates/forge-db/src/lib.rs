//! SQLite persistence for ZXraw Explorer: file index, media metadata, ratings/labels/tags,
//! collections, saved searches, thumbnail-cache index, indexing state and settings.
//!
//! * One [`Db`] wraps one SQLite connection behind a mutex (`Db: Send + Sync`), so it can
//!   be shared as `Arc<Db>`. Open a second `Db` on the same file for a concurrent reader;
//!   WAL mode lets readers proceed while the indexer writes.
//! * All user-provided values reach SQL as bound parameters — never interpolated.
//! * Timestamps are Unix epoch **milliseconds** (`i64`) everywhere.
//! * Paths are stored as full strings; `path` is unique (ASCII case-insensitive, as on
//!   Windows). Rows are never deleted when files disappear (`present = 0`), so annotations
//!   survive offline drives and can be moved with [`Db::relink`].

mod annotations;
mod collections;
mod error;
mod files;
pub mod indexer;
mod schema;
mod search;
mod settings;
mod thumbs;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use serde::Serialize;

pub use annotations::{Annotation, AnnotationChange, TagCount};
pub use collections::{
    Collection, CollectionExport, CollectionId, CollectionKind, CollectionsExport, ImportReport,
    SavedSearch, SmartCollectionConflict, SmartCollectionConflictChoice,
};
pub use error::{DbError, Result};
pub use files::{
    FileId, FileRecord, ImageMeta, NewFile, RelinkConflict, RelinkReport, VideoMeta, Volume,
    VolumeId, VolumeInfo, media_kind_from_str, media_kind_str, volume_root_of,
};
pub use indexer::{IndexOutcome, IndexReport, Indexer, ReconcileReport, RootReport};
pub use schema::latest_version;
pub use search::{CompiledQuery, SearchOptions, SearchScope, SortField, compile_query};
pub use settings::{ExclusionKind, Exclusions, IndexRoot, IndexState, ScanStatus};
pub use thumbs::ThumbRecord;

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Canonical stored form of a path. On Windows `/` is normalized to `\` (both are valid
/// separators there) so lookups match regardless of how a caller joined the path.
pub(crate) fn path_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) && s.contains('/') {
        s.replace('/', "\\")
    } else {
        s.into_owned()
    }
}

/// Key form of a stored path for comparisons outside SQL. Windows paths are case-insensitive,
/// so keys are lowercased there; Linux paths are case-sensitive and used as-is.
pub(crate) fn path_key(s: &str) -> String {
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s.to_string()
    }
}

/// ASCII case folding for path equality in relink (SQLite `NOCASE` also folds ASCII only).
/// Windows only; Linux paths compare exactly.
pub(crate) fn fold_ascii(s: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(s.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Packed contiguous in-memory name index for sub-millisecond substring search (`name:`).
/// Validated against `(PRAGMA data_version, files_gen)` before every use so any mutation of
/// `files` (local or from another connection) refreshes it automatically without invalidating
/// on unrelated writes to `index_state`, `annotations`, or `settings`.
#[derive(Default)]
pub(crate) struct NameIndex {
    valid: bool,
    data_version: i64,
    files_gen: u64,
    /// All lowercased file names concatenated with `b'\0'` separators.
    buf: Vec<u8>,
    /// Start byte offset of each entry in `buf`, plus a trailing sentinel `buf.len()`.
    offsets: Vec<u32>,
    /// Corresponding `files.id` for each entry.
    ids: Vec<i64>,
}

impl NameIndex {
    pub(crate) fn is_fresh(&self, data_version: i64, files_gen: u64) -> bool {
        self.valid && self.data_version == data_version && self.files_gen == files_gen
    }

    pub(crate) fn rebuild_from_conn(
        &mut self,
        conn: &Connection,
        data_version: i64,
        files_gen: u64,
    ) -> Result<()> {
        self.valid = false;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        let cap = count.max(0) as usize;
        self.buf.clear();
        self.buf.reserve(cap.saturating_mul(24));
        self.offsets.clear();
        self.offsets.reserve(cap + 1);
        self.ids.clear();
        self.ids.reserve(cap);

        let mut st = conn.prepare_cached("SELECT id, name_lc FROM files")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let name = r
                .get_ref(1)?
                .as_str()
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e)))?;
            if self.buf.len() + name.len() + 1 > u32::MAX as usize {
                self.valid = false;
                return Ok(());
            }
            self.offsets.push(self.buf.len() as u32);
            self.ids.push(id);
            self.buf.extend_from_slice(name.as_bytes());
            self.buf.push(0);
        }
        self.offsets.push(self.buf.len() as u32);
        self.data_version = data_version;
        self.files_gen = files_gen;
        self.valid = true;
        Ok(())
    }

    pub(crate) fn populate_direct(
        &mut self,
        data_version: i64,
        files_gen: u64,
        buf: Vec<u8>,
        offsets: Vec<u32>,
        ids: Vec<i64>,
    ) {
        self.buf = buf;
        self.offsets = offsets;
        self.ids = ids;
        self.data_version = data_version;
        self.files_gen = files_gen;
        self.valid = true;
    }

    /// Find all `files.id` whose `name_lc` contains `needle` (already lowercased).
    /// Returns `None` if matches exceed `max_hits` (caller falls back to SQL `instr`).
    pub(crate) fn find_contains(&self, needle: &str, max_hits: usize) -> Option<Vec<i64>> {
        if !self.valid || needle.is_empty() || needle.as_bytes().contains(&0) {
            return None;
        }
        let nb = needle.as_bytes();
        let buf = self.buf.as_slice();
        if buf.len() < nb.len() {
            return Some(Vec::new());
        }
        if buf.len() >= 1_048_576 {
            // Parallel scan across 4 chunks split cleanly on NUL entry boundaries.
            let n_entries = self.ids.len();
            let parts = 4usize.min(n_entries / 4096).max(1);
            if parts > 1 {
                let per_part = n_entries.div_ceil(parts);
                let mut bounds = Vec::with_capacity(parts);
                for p in 0..parts {
                    let e_start = p * per_part;
                    let e_end = ((p + 1) * per_part).min(n_entries);
                    if e_start < e_end {
                        bounds.push((e_start, e_end));
                    }
                }
                let partial: Vec<Option<Vec<i64>>> = std::thread::scope(|s| {
                    let handles: Vec<_> = bounds
                        .into_iter()
                        .map(|(e_start, e_end)| {
                            s.spawn(move || {
                                scan_range_swar(
                                    buf,
                                    &self.offsets,
                                    &self.ids,
                                    e_start,
                                    e_end,
                                    nb,
                                    max_hits,
                                )
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("name index scan worker panicked"))
                        .collect()
                });
                let mut out = Vec::new();
                for chunk in partial {
                    let c = chunk?;
                    if out.len() + c.len() > max_hits {
                        return None;
                    }
                    out.extend(c);
                }
                return Some(out);
            }
        }
        scan_range_swar(buf, &self.offsets, &self.ids, 0, self.ids.len(), nb, max_hits)
    }
}

/// SWAR 8-byte rarest-byte substring scan over `buf[offsets[e_start]..offsets[e_end]]`.
/// Because entries are separated by `\0` and `needle` contains no `\0`, matches cannot span
/// across entry boundaries.
fn scan_range_swar(
    buf: &[u8],
    offsets: &[u32],
    ids: &[i64],
    e_start: usize,
    e_end: usize,
    needle: &[u8],
    max_hits: usize,
) -> Option<Vec<i64>> {
    let n = needle.len();
    let byte_start = offsets[e_start] as usize;
    let byte_end = offsets[e_end] as usize;
    if byte_end.saturating_sub(byte_start) < n {
        return Some(Vec::new());
    }
    // Anchor on the last byte of `needle`: file prefixes like "img_" repeat across hundreds of
    // thousands of rows, whereas the trailing character is typically far more selective.
    let anchor_off = n - 1;
    let anchor = needle[anchor_off];
    let first = needle[0];
    let splat = u64::from_ne_bytes([anchor; 8]);
    let mut hits = Vec::new();
    let mut pos = byte_start + anchor_off;
    let limit = byte_end;

    while pos < limit {
        // Fast 8-byte SWAR scan for `anchor`.
        while pos + 8 <= limit {
            let word = u64::from_ne_bytes(buf[pos..pos + 8].try_into().unwrap());
            let x = word ^ splat;
            let has_zero =
                x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
            if has_zero != 0 {
                #[cfg(target_endian = "little")]
                let delta = (has_zero.trailing_zeros() >> 3) as usize;
                #[cfg(target_endian = "big")]
                let delta = (has_zero.leading_zeros() >> 3) as usize;
                pos += delta;
                break;
            }
            pos += 8;
        }
        if pos >= limit {
            break;
        }
        if buf[pos] == anchor {
            let cand = pos - anchor_off;
            if buf[cand] == first && buf[cand..cand + n] == *needle {
                // Locate entry index within [e_start..e_end) via binary search on `offsets`.
                let sub = &offsets[e_start..=e_end];
                let rel = sub.partition_point(|&o| (o as usize) <= cand) - 1;
                let entry_idx = e_start + rel;
                hits.push(ids[entry_idx]);
                if hits.len() > max_hits {
                    return None;
                }
                // Jump directly past this entry's NUL terminator so we never report it twice.
                let next_entry_start = offsets[entry_idx + 1] as usize;
                pos = next_entry_start + anchor_off;
                continue;
            }
        }
        pos += 1;
    }
    Some(hits)
}

/// Handle to the ZXraw Explorer database.
pub struct Db {
    conn: Mutex<Connection>,
    name_index: Mutex<NameIndex>,
    files_gen: AtomicU64,
    path: Option<PathBuf>,
    recovered_from: Option<PathBuf>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db")
            .field("path", &self.path)
            .field("recovered_from", &self.recovered_from)
            .finish()
    }
}

impl Db {
    /// Open (creating if needed) the database at `path` and apply pending migrations.
    ///
    /// If the file is corrupt or not a SQLite database, it (and its `-wal`/`-shm`
    /// companions) is renamed aside to `<name>.corrupt-<timestamp>` and a fresh database
    /// is created; [`Db::recovered_corrupt_file`] then returns the renamed path so the UI
    /// can tell the user.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| DbError::io(parent, e))?;
        }
        match open_conn(&path) {
            Ok(conn) => Ok(Self {
                conn: Mutex::new(conn),
                name_index: Mutex::new(NameIndex::default()),
                files_gen: AtomicU64::new(0),
                path: Some(path),
                recovered_from: None,
            }),
            Err(e) if e.is_corruption() => {
                let aside = move_aside(&path)?;
                tracing::error!(
                    "database {} is corrupt ({e}); moved to {} and starting fresh",
                    path.display(),
                    aside.display()
                );
                let conn = open_conn(&path)?;
                Ok(Self {
                    conn: Mutex::new(conn),
                    name_index: Mutex::new(NameIndex::default()),
                    files_gen: AtomicU64::new(0),
                    path: Some(path),
                    recovered_from: Some(aside),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// A private in-memory database (tests, previews).
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            name_index: Mutex::new(NameIndex::default()),
            files_gen: AtomicU64::new(0),
            path: None,
            recovered_from: None,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// If opening found a corrupt database, where the bad file was moved.
    pub fn recovered_corrupt_file(&self) -> Option<&Path> {
        self.recovered_from.as_deref()
    }

    pub fn schema_version(&self) -> Result<i64> {
        self.with_conn(|c| schema::current_version(c))
    }

    /// Full `PRAGMA integrity_check`. Returns an empty vector when the database is fine.
    /// Expensive on large databases; run it from a maintenance job.
    pub fn integrity_check(&self) -> Result<Vec<String>> {
        self.with_conn(|c| {
            let mut st = c.prepare("PRAGMA integrity_check")?;
            let rows: Vec<String> = st
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows.into_iter().filter(|r| r != "ok").collect())
        })
    }

    /// Reclaim space and refresh planner statistics.
    pub fn optimize(&self) -> Result<()> {
        self.with_conn(|c| {
            c.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
    }

    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut c = self.conn.lock();
        f(&mut c)
    }

    /// Run `f` inside one transaction and, if `should_bump(&out)` is true, increment
    /// `files_gen` while still holding `self.conn` right after `tx.commit()` succeeds so
    /// concurrent readers never observe committed `files` changes with a stale `NameIndex`.
    pub(crate) fn with_files_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
        should_bump: impl FnOnce(&T) -> bool,
    ) -> Result<T> {
        self.with_conn(|c| {
            let tx = c.transaction()?;
            let out = f(&tx)?;
            tx.commit()?;
            if should_bump(&out) {
                self.files_gen.fetch_add(1, Ordering::Release);
            }
            Ok(out)
        })
    }

    /// Like [`Db::with_files_tx`], acquiring an `IMMEDIATE` write transaction so no external
    /// connection can commit between reading `(pre_data_version, pre_files_gen)` and
    /// `tx.commit()`, and returning `(out, data_version, post_files_gen)`.
    ///
    /// Because `BEGIN IMMEDIATE` blocks external commits until `tx.commit()` and same-connection
    /// commits do not change `PRAGMA data_version`, `pre_dv` is the exact `data_version` at
    /// commit time (re-querying after `tx.commit()` could absorb a concurrent external commit).
    pub(crate) fn with_files_tx_versioned<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>, i64, u64) -> Result<T>,
        should_bump: impl FnOnce(&T) -> bool,
    ) -> Result<(T, i64, u64)> {
        self.with_conn(|c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let pre_dv: i64 = tx.query_row("PRAGMA data_version", [], |r| r.get(0))?;
            let pre_fgen = self.files_gen.load(Ordering::Acquire);
            let out = f(&tx, pre_dv, pre_fgen)?;
            tx.commit()?;
            let post_fgen = if should_bump(&out) {
                self.files_gen.fetch_add(1, Ordering::AcqRel) + 1
            } else {
                self.files_gen.load(Ordering::Acquire)
            };
            Ok((out, pre_dv, post_fgen))
        })
    }

    /// Acquire the connection and ensure the in-memory [`NameIndex`] matches the database's
    /// current `(PRAGMA data_version, files_gen)` state.
    pub(crate) fn with_conn_and_name_index<T>(
        &self,
        f: impl FnOnce(&mut Connection, &NameIndex) -> Result<T>,
    ) -> Result<T> {
        let mut c = self.conn.lock();
        let data_version: i64 = c.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let fgen = self.files_gen.load(Ordering::Acquire);
        let mut idx = self.name_index.lock();
        if !idx.is_fresh(data_version, fgen) {
            idx.rebuild_from_conn(&c, data_version, fgen)?;
        }
        f(&mut c, &idx)
    }

    /// Populate `NameIndex` directly after a bulk empty-table insert only if both
    /// `PRAGMA data_version` (external writers) and `files_gen` (same-connection writers)
    /// still match the values captured under `self.conn` at insert commit.
    /// Otherwise marks `NameIndex` invalid so the next search rebuilds from SQLite.
    pub(crate) fn refresh_name_index_after_bulk(
        &self,
        expected_data_version: i64,
        expected_files_gen: u64,
        buf: Vec<u8>,
        offsets: Vec<u32>,
        ids: Vec<i64>,
    ) -> Result<()> {
        let c = self.conn.lock();
        let data_version: i64 = c.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let current_fgen = self.files_gen.load(Ordering::Acquire);
        let mut idx = self.name_index.lock();
        if data_version == expected_data_version && current_fgen == expected_files_gen {
            idx.populate_direct(data_version, current_fgen, buf, offsets, ids);
        } else {
            idx.valid = false;
        }
        Ok(())
    }

    /// Run `f` inside one transaction (committed if `f` succeeds).
    pub(crate) fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_conn(|c| {
            let tx = c.transaction()?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Database-wide counters for a status/maintenance page.
    pub fn stats(&self) -> Result<DbStats> {
        self.with_conn(|c| {
            let one = |sql: &str| -> rusqlite::Result<i64> { c.query_row(sql, [], |r| r.get(0)) };
            let mut st = c.prepare(
                "SELECT media_kind, COUNT(*), COALESCE(SUM(size), 0) FROM files
                 WHERE present = 1 AND kind = 'file' GROUP BY media_kind ORDER BY 2 DESC",
            )?;
            let by_media_kind = st
                .query_map([], |r| {
                    Ok(MediaKindStats {
                        media_kind: r.get(0)?,
                        files: r.get::<_, i64>(1)? as u64,
                        bytes: r.get::<_, i64>(2)? as u64,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let page_count = one("PRAGMA page_count")?;
            let page_size = one("PRAGMA page_size")?;
            Ok(DbStats {
                files: one("SELECT COUNT(*) FROM files WHERE kind <> 'dir'")? as u64,
                dirs: one("SELECT COUNT(*) FROM files WHERE kind = 'dir'")? as u64,
                present: one("SELECT COUNT(*) FROM files WHERE present = 1")? as u64,
                offline: one("SELECT COUNT(*) FROM files WHERE present = 0")? as u64,
                total_bytes: one(
                    "SELECT COALESCE(SUM(size), 0) FROM files WHERE present = 1 AND kind = 'file'",
                )? as u64,
                by_media_kind,
                volumes: one("SELECT COUNT(*) FROM volumes")? as u64,
                image_meta: one("SELECT COUNT(*) FROM image_meta")? as u64,
                video_meta: one("SELECT COUNT(*) FROM video_meta")? as u64,
                rated: one("SELECT COUNT(*) FROM annotations WHERE rating > 0")? as u64,
                labeled: one("SELECT COUNT(*) FROM annotations WHERE label IS NOT NULL")? as u64,
                tags: one("SELECT COUNT(*) FROM tags")? as u64,
                tagged_files: one("SELECT COUNT(DISTINCT file_id) FROM file_tags")? as u64,
                collections: one("SELECT COUNT(*) FROM collections")? as u64,
                saved_searches: one("SELECT COUNT(*) FROM saved_searches")? as u64,
                thumbs: one("SELECT COUNT(*) FROM thumbs")? as u64,
                thumb_bytes: one("SELECT COALESCE(SUM(bytes), 0) FROM thumbs")? as u64,
                db_bytes: (page_count * page_size) as u64,
            })
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MediaKindStats {
    pub media_kind: String,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DbStats {
    /// Files and links (not folders), present or not.
    pub files: u64,
    pub dirs: u64,
    pub present: u64,
    pub offline: u64,
    /// Bytes of present files.
    pub total_bytes: u64,
    pub by_media_kind: Vec<MediaKindStats>,
    pub volumes: u64,
    pub image_meta: u64,
    pub video_meta: u64,
    pub rated: u64,
    pub labeled: u64,
    pub tags: u64,
    pub tagged_files: u64,
    pub collections: u64,
    pub saved_searches: u64,
    pub thumbs: u64,
    pub thumb_bytes: u64,
    pub db_bytes: u64,
}

fn open_conn(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    configure(&mut conn)?;
    Ok(conn)
}

fn configure(conn: &mut Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    // Reading the journal mode touches the file header: a non-database file fails here.
    let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -64000;
         PRAGMA mmap_size = 268435456;
         PRAGMA threads = 4;",
    )?;
    register_functions(conn)?;
    schema::migrate(conn)?;
    Ok(())
}

/// `regexp(pattern, text)` (backs the `REGEXP` operator) and `ulower(text)` (Unicode
/// lowercase; SQLite's built-in `lower()` only folds ASCII).
fn register_functions(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("regexp", 2, flags, |ctx| {
        let re = ctx.get_or_create_aux(
            0,
            |v| -> std::result::Result<regex::Regex, Box<dyn std::error::Error + Send + Sync>> {
                let p = v.as_str()?;
                Ok(forge_core::query::build_name_regex(p)?)
            },
        )?;
        let text = match ctx.get_raw(1) {
            rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
            _ => return Ok(false),
        };
        Ok(re.is_match(&text))
    })?;
    conn.create_scalar_function("ulower", 1, flags, |ctx| {
        Ok(match ctx.get_raw(0) {
            rusqlite::types::ValueRef::Text(t) => Some(String::from_utf8_lossy(t).to_lowercase()),
            _ => None,
        })
    })?;
    Ok(())
}

/// Rename a corrupt database (and its WAL/SHM files) aside. Returns the new main path.
fn move_aside(path: &Path) -> Result<PathBuf> {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "forge.db".into());
    let mut aside = path.with_file_name(format!("{file_name}.corrupt-{ts}"));
    let mut n = 1;
    while aside.exists() {
        aside = path.with_file_name(format!("{file_name}.corrupt-{ts}-{n}"));
        n += 1;
    }
    std::fs::rename(path, &aside).map_err(|e| DbError::io(path, e))?;
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", path.display()));
        if side.exists() {
            let to = PathBuf::from(format!("{}{suffix}", aside.display()));
            if std::fs::rename(&side, &to).is_err() {
                // A stale WAL next to a fresh database would be replayed into it.
                let _ = std::fs::remove_file(&side);
            }
        }
    }
    Ok(aside)
}

/// Test fixture path in the local platform's syntax. Fixtures are written as Windows paths
/// (`C:\photos\a.jpg`); elsewhere they become `/C/photos/a.jpg`, so the same logic runs on
/// absolute paths with a drive-like top level.
#[cfg(test)]
pub(crate) fn wp(s: &str) -> String {
    if cfg!(windows) {
        return s.to_string();
    }
    let (drive, rest) = match s.as_bytes() {
        [d, b':', ..] if d.is_ascii_alphabetic() => (format!("/{}", *d as char), &s[2..]),
        _ => (String::new(), s),
    };
    format!("{drive}{}", rest.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Migration, migrate_with};

    #[test]
    fn migrations_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("forge.db");
        {
            let db = Db::open(&p).unwrap();
            assert_eq!(db.schema_version().unwrap(), latest_version());
            assert!(db.recovered_corrupt_file().is_none());
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), latest_version());
        let n: i64 = db
            .with_conn(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(n, schema::MIGRATIONS.len() as i64);
        // WAL + foreign keys are on.
        let (mode, fk): (String, i64) = db
            .with_conn(|c| {
                Ok((
                    c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
                    c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(fk, 1);
        assert!(db.integrity_check().unwrap().is_empty());
    }

    #[test]
    fn forward_only_migrations_apply_only_new_versions() {
        let mut c = Connection::open_in_memory().unwrap();
        let v1 = [Migration {
            version: 1,
            description: "a",
            sql: "CREATE TABLE a(x);",
        }];
        assert_eq!(migrate_with(&mut c, &v1).unwrap(), vec![1]);
        assert!(migrate_with(&mut c, &v1).unwrap().is_empty());
        let v2 = [
            Migration {
                version: 1,
                description: "a",
                sql: "CREATE TABLE a(x);",
            },
            Migration {
                version: 2,
                description: "b",
                sql: "CREATE TABLE b(y);",
            },
        ];
        assert_eq!(migrate_with(&mut c, &v2).unwrap(), vec![2]);
        // An older build refuses a newer database instead of corrupting it.
        assert!(matches!(
            migrate_with(&mut c, &v1),
            Err(DbError::NewerSchema {
                found: 2,
                supported: 1
            })
        ));
        // A failing migration rolls back entirely.
        let bad = [
            Migration {
                version: 1,
                description: "a",
                sql: "",
            },
            Migration {
                version: 2,
                description: "b",
                sql: "",
            },
            Migration {
                version: 3,
                description: "c",
                sql: "CREATE TABLE c(z); SYNTAX ERROR;",
            },
        ];
        assert!(migrate_with(&mut c, &bad).is_err());
        assert_eq!(schema::current_version(&c).unwrap(), 2);
        let has_c: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'c'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_c, 0);
    }

    #[test]
    fn corrupt_file_is_moved_aside_and_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("forge.db");
        std::fs::write(&p, b"this is definitely not a sqlite database ".repeat(200)).unwrap();
        std::fs::write(dir.path().join("forge.db-wal"), b"junk").unwrap();
        let db = Db::open(&p).unwrap();
        let aside = db
            .recovered_corrupt_file()
            .expect("recovered")
            .to_path_buf();
        assert!(
            aside
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("forge.db.corrupt-")
        );
        assert!(aside.exists());
        assert_eq!(db.schema_version().unwrap(), latest_version());
        assert!(db.stats().unwrap().files == 0);
        drop(db);
        // Re-opening the fresh database is clean.
        let db = Db::open(&p).unwrap();
        assert!(db.recovered_corrupt_file().is_none());
    }

    #[test]
    fn damaged_header_of_real_database_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("forge.db");
        {
            let db = Db::open(&p).unwrap();
            db.set_setting("k", "v").unwrap();
            db.optimize().unwrap();
        }
        let mut bytes = std::fs::read(&p).unwrap();
        for b in bytes.iter_mut().take(100) {
            *b = 0xAB;
        }
        std::fs::write(&p, bytes).unwrap();
        let db = Db::open(&p).unwrap();
        assert!(db.recovered_corrupt_file().is_some());
        assert_eq!(db.setting("k").unwrap(), None);
    }

    #[test]
    fn db_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Db>();
    }
}
