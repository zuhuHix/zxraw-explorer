//! Versioned, forward-only schema migrations.
//!
//! Each migration runs in its own transaction together with the row recording it in
//! `schema_migrations`, so a crash mid-migration leaves the previous version intact.
//! Never edit a released migration; append a new one.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{DbError, Result};
use crate::now_ms;

pub struct Migration {
    pub version: i64,
    pub description: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        description: "initial schema",
        sql: V1,
    },
    Migration {
        version: 2,
        description: "notes: clear blank notes, index files with notes",
        sql: V2,
    },
    Migration {
        version: 3,
        description: "index clock: monotonic pass ids and indexed_at stamps",
        sql: V3,
    },
    Migration {
        version: 4,
        description: "search speed: composite present indexes on ext and name",
        sql: V4,
    },
];

/// Highest schema version this build understands.
pub fn latest_version() -> i64 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

const V1: &str = r#"
CREATE TABLE volumes (
    id          INTEGER PRIMARY KEY,
    serial      TEXT UNIQUE,              -- volume serial / GUID when known
    label       TEXT,
    root        TEXT NOT NULL,            -- last known mount root, e.g. 'E:\'
    last_seen   INTEGER                   -- unix ms
);
CREATE INDEX idx_volumes_root ON volumes(root);

-- Files and folders. Rows are never deleted when a file disappears: `present` is cleared
-- instead, so ratings/tags/collections survive offline drives and can be relinked.
CREATE TABLE files (
    id            INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL REFERENCES volumes(id),
    path          TEXT NOT NULL COLLATE NOCASE UNIQUE,
    path_lc       TEXT NOT NULL,          -- Unicode-lowercased path for substring search
    parent_path   TEXT NOT NULL COLLATE NOCASE,
    name          TEXT NOT NULL,
    name_lc       TEXT NOT NULL,
    ext           TEXT NOT NULL DEFAULT '',
    size          INTEGER NOT NULL DEFAULT 0,
    mtime         INTEGER,                -- unix ms
    ctime         INTEGER,                -- unix ms
    kind          TEXT NOT NULL,          -- file | dir | link
    media_kind    TEXT NOT NULL,          -- image | raw | video | audio | ... | other
    indexed_at    INTEGER NOT NULL,       -- unix ms of last upsert
    present       INTEGER NOT NULL DEFAULT 1,
    seen_scan     INTEGER,                -- id of the last indexer pass that saw this row
    partial_hash  TEXT,                   -- quick prefilter hash (hex)
    full_hash     TEXT                    -- BLAKE3 of full contents (hex)
);
CREATE INDEX idx_files_name   ON files(name_lc);
CREATE INDEX idx_files_ext    ON files(ext);
CREATE INDEX idx_files_parent ON files(parent_path);
CREATE INDEX idx_files_size   ON files(size);
CREATE INDEX idx_files_mtime  ON files(mtime);
CREATE INDEX idx_files_volume ON files(volume_id);
CREATE INDEX idx_files_full_hash ON files(full_hash) WHERE full_hash IS NOT NULL;

CREATE TABLE image_meta (
    file_id        INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    width          INTEGER,
    height         INTEGER,
    camera_make    TEXT,
    camera_model   TEXT,
    lens           TEXT,
    focal_length   REAL,                  -- mm
    aperture       REAL,                  -- f-number
    shutter        REAL,                  -- seconds
    iso            INTEGER,
    exposure_comp  REAL,                  -- EV
    taken_at       INTEGER,               -- unix ms
    gps_lat        REAL,
    gps_lon        REAL,
    orientation    INTEGER,
    color_space    TEXT,
    bit_depth      INTEGER,
    source_mtime   INTEGER,               -- files.mtime when extracted (staleness check)
    extracted_at   INTEGER NOT NULL
);
CREATE INDEX idx_image_meta_taken ON image_meta(taken_at);

CREATE TABLE video_meta (
    file_id        INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    duration       REAL,                  -- seconds
    width          INTEGER,
    height         INTEGER,
    fps            REAL,
    vfr            INTEGER NOT NULL DEFAULT 0,
    codec          TEXT,
    bit_depth      INTEGER,
    chroma         TEXT,                  -- e.g. 4:2:2
    bitrate        INTEGER,               -- bits/s
    audio_streams  INTEGER,
    hdr            TEXT,                  -- e.g. PQ, HLG; NULL = SDR/unknown
    rotation       INTEGER,
    timecode       TEXT,
    camera         TEXT,
    recorded_at    INTEGER,               -- unix ms
    source_mtime   INTEGER,
    extracted_at   INTEGER NOT NULL
);
CREATE INDEX idx_video_meta_recorded ON video_meta(recorded_at);

CREATE TABLE annotations (
    file_id     INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    rating      INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
    label       TEXT CHECK (label IN ('red','yellow','green','blue','purple')),
    pick        INTEGER NOT NULL DEFAULT 0 CHECK (pick IN (-1, 0, 1)),
    notes       TEXT,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX idx_annotations_rating ON annotations(rating);

CREATE TABLE tags (
    id       INTEGER PRIMARY KEY,
    name     TEXT NOT NULL,
    name_lc  TEXT NOT NULL UNIQUE
);
CREATE TABLE file_tags (
    file_id  INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    tag_id   INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (file_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX idx_file_tags_tag ON file_tags(tag_id);

CREATE TABLE collections (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    name_lc     TEXT NOT NULL UNIQUE,
    kind        TEXT NOT NULL CHECK (kind IN ('manual', 'smart')),
    query       TEXT,                     -- smart collections: query string
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE TABLE collection_items (
    collection_id  INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    file_id        INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    position       INTEGER NOT NULL,
    PRIMARY KEY (collection_id, file_id)
) WITHOUT ROWID;
CREATE INDEX idx_collection_items_pos  ON collection_items(collection_id, position);
CREATE INDEX idx_collection_items_file ON collection_items(file_id);

CREATE TABLE saved_searches (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    name_lc     TEXT NOT NULL UNIQUE,
    query       TEXT NOT NULL,
    sort        TEXT,                     -- JSON-encoded SearchOptions sort, optional
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE thumbs (
    key          TEXT PRIMARY KEY,
    path         TEXT NOT NULL,           -- source file
    size         INTEGER NOT NULL,        -- source size
    mtime        INTEGER,                 -- source mtime (unix ms)
    width        INTEGER NOT NULL,
    height       INTEGER NOT NULL,
    last_access  INTEGER NOT NULL,
    bytes        INTEGER NOT NULL         -- size of the cached thumbnail on disk
);
CREATE INDEX idx_thumbs_access ON thumbs(last_access);
CREATE INDEX idx_thumbs_path ON thumbs(path);

CREATE TABLE index_roots (
    id                INTEGER PRIMARY KEY,
    path              TEXT NOT NULL COLLATE NOCASE UNIQUE,
    enabled           INTEGER NOT NULL DEFAULT 1,
    added_at          INTEGER NOT NULL,
    last_complete_at  INTEGER
);
CREATE TABLE index_exclusions (
    id     INTEGER PRIMARY KEY,
    kind   TEXT NOT NULL CHECK (kind IN ('folder', 'ext', 'name')),
    value  TEXT NOT NULL,                 -- lowercased
    UNIQUE (kind, value)
);
-- Resumable indexing checkpoint, one row per root. `pending` (JSON array of folders still
-- to list) is written in the same transaction as each batch of file rows.
CREATE TABLE index_state (
    root_id      INTEGER PRIMARY KEY REFERENCES index_roots(id) ON DELETE CASCADE,
    scan_id      INTEGER NOT NULL,
    status       TEXT NOT NULL CHECK (status IN ('running', 'interrupted', 'complete', 'unavailable')),
    started_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    finished_at  INTEGER,
    pending      TEXT NOT NULL DEFAULT '[]',
    items_seen   INTEGER NOT NULL DEFAULT 0,
    errors       INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT
);

CREATE TABLE settings (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  INTEGER NOT NULL
);
"#;

const V2: &str = r#"
-- Blank notes were once stored as text; treat them as no note.
UPDATE annotations SET notes = NULL WHERE notes IS NOT NULL AND trim(notes) = '';
CREATE INDEX IF NOT EXISTS idx_annotations_notes ON annotations(file_id) WHERE notes IS NOT NULL;
"#;

const V3: &str = r#"
-- Monotonic "index clock" (unix ms, never decreases): new indexer pass ids are taken
-- strictly above it and every indexed_at stamp is at least it, so a pass's end sweep can
-- tell earlier rows from rows refreshed during the pass even when passes start in the same
-- millisecond or the wall clock is set back. Seeded from existing rows and pass ids.
CREATE TABLE index_clock (
    id     INTEGER PRIMARY KEY CHECK (id = 1),
    value  INTEGER NOT NULL
);
INSERT INTO index_clock(id, value)
SELECT 1, max(COALESCE((SELECT MAX(indexed_at) FROM files), 0),
              COALESCE((SELECT MAX(scan_id) FROM index_state), 0));
-- Checkpoints from older builds may carry a pass id equal to earlier rows' indexed_at,
-- which would let rows escape the end sweep; restart those passes from the top.
UPDATE index_state SET pending = '[]' WHERE status <> 'complete';
"#;

const V4: &str = r#"
-- Replace single-column ext and name indexes with composite (ext, present, name_lc) and
-- (present, name_lc) so `ext:jpg` and default name-sorted queries with LIMIT read only
-- matching present rows already in order without a temp B-tree sort.
DROP INDEX IF EXISTS idx_files_ext;
DROP INDEX IF EXISTS idx_files_name;
CREATE INDEX IF NOT EXISTS idx_files_ext_present_name ON files(ext, present, name_lc);
CREATE INDEX IF NOT EXISTS idx_files_present_name ON files(present, name_lc);
"#;

/// Path columns are `COLLATE NOCASE` (ASCII case-insensitive) because Windows paths are.
/// Linux file systems are case-sensitive, so there `IMG.jpg` and `img.jpg` are two files and
/// must be two rows; the collation is swapped to `BINARY` when the migration runs.
fn platform_sql(sql: &'static str) -> Cow<'static, str> {
    if cfg!(windows) || !sql.contains("COLLATE NOCASE") {
        Cow::Borrowed(sql)
    } else {
        Cow::Owned(sql.replace("COLLATE NOCASE", "COLLATE BINARY"))
    }
}

/// Internal `settings` key storing JSON-encoded DDL statements temporarily dropped during a
/// bulk empty-table index load. Replayed on startup if the process crashed before restoring.
pub(crate) const DEFERRED_FILES_DDL_KEY: &str = "__internal_deferred_files_ddl";

/// Make a saved `CREATE INDEX` / `CREATE TRIGGER` DDL statement idempotent for crash replay.
pub(crate) fn idempotent_ddl(sql: &str) -> Cow<'_, str> {
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    if upper.contains("IF NOT EXISTS") {
        return Cow::Borrowed(sql);
    }
    if upper.starts_with("CREATE INDEX ") {
        return Cow::Owned(format!("CREATE INDEX IF NOT EXISTS {}", &trimmed[13..]));
    }
    if upper.starts_with("CREATE UNIQUE INDEX ") {
        return Cow::Owned(format!(
            "CREATE UNIQUE INDEX IF NOT EXISTS {}",
            &trimmed[20..]
        ));
    }
    if upper.starts_with("CREATE TRIGGER ") {
        return Cow::Owned(format!("CREATE TRIGGER IF NOT EXISTS {}", &trimmed[15..]));
    }
    Cow::Borrowed(sql)
}

/// Replay any deferred `files` indexes/triggers left behind by a crashed bulk index pass.
pub(crate) fn recover_deferred_ddl(conn: &mut Connection) -> Result<()> {
    let saved: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [DEFERRED_FILES_DDL_KEY],
            |r| r.get(0),
        )
        .optional()?;
    let Some(json) = saved else {
        return Ok(());
    };
    let ddls: Vec<String> = serde_json::from_str(&json)?;
    tracing::warn!(
        count = ddls.len(),
        "recovering deferred files indexes/triggers after interrupted bulk index"
    );
    let tx = conn.transaction()?;
    for sql in &ddls {
        tx.execute_batch(&idempotent_ddl(sql))?;
    }
    tx.execute("DELETE FROM settings WHERE key = ?1", [DEFERRED_FILES_DDL_KEY])?;
    tx.commit()?;
    Ok(())
}

/// Apply all pending migrations. Returns the versions applied by this call.
pub(crate) fn migrate(conn: &mut Connection) -> Result<Vec<i64>> {
    let applied = migrate_with(conn, MIGRATIONS)?;
    #[cfg(not(windows))]
    case_sensitive_paths(conn)?;
    recover_deferred_ddl(conn)?;
    Ok(applied)
}

/// Tables whose path columns are `COLLATE NOCASE` on Windows (see [`platform_sql`]).
#[cfg(not(windows))]
const PATH_TABLES: [&str; 2] = ["files", "index_roots"];

/// Off Windows: a database whose path columns are still `COLLATE NOCASE` (made on Windows and
/// copied over) has those tables rebuilt with `BINARY`, as a new one gets, so names differing
/// only in case are two rows. SQLite's own recipe: create the new table, copy the rows, drop
/// the old one, rename, recreate its indexes; foreign keys are off meanwhile and checked
/// before the commit. Rows can't collide: `NOCASE` was the stricter key.
/// Assumes the tables have no triggers or views on them (true of this schema): only their
/// indexes are recreated, so a trigger or view added later must be recreated here too.
#[cfg(not(windows))]
fn case_sensitive_paths(conn: &mut Connection) -> Result<()> {
    for table in PATH_TABLES {
        let sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .optional()?;
        let Some(sql) = sql.filter(|s| s.contains("COLLATE NOCASE")) else {
            continue;
        };
        tracing::warn!("{table}: paths are case-insensitive (a Windows database); rebuilding");
        let indexes: Vec<String> = conn
            .prepare(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL",
            )?
            .query_map([table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let triggers: Vec<String> = conn
            .prepare(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'trigger' AND tbl_name = ?1 AND sql IS NOT NULL",
            )?
            .query_map([table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let create = sql
            .replacen(
                &format!("CREATE TABLE {table}"),
                &format!("CREATE TABLE {table}_binary"),
                1,
            )
            .replace("COLLATE NOCASE", "COLLATE BINARY");
        let keys: bool = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA foreign_keys = OFF")?;
        let rebuilt = (|| -> Result<()> {
            let tx = conn.transaction()?;
            tx.execute_batch(&create)?;
            tx.execute_batch(&format!(
                "INSERT INTO {table}_binary SELECT * FROM {table};
                 DROP TABLE {table};
                 ALTER TABLE {table}_binary RENAME TO {table};"
            ))?;
            for index in &indexes {
                tx.execute_batch(index)?;
            }
            for trigger in &triggers {
                tx.execute_batch(trigger)?;
            }
            let broken: i64 =
                tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            if broken != 0 {
                return Err(rusqlite::Error::InvalidQuery.into());
            }
            tx.commit()?;
            Ok(())
        })();
        if keys {
            conn.execute_batch("PRAGMA foreign_keys = ON")?;
        }
        rebuilt?;
    }
    Ok(())
}

pub(crate) fn migrate_with(conn: &mut Connection, migrations: &[Migration]) -> Result<Vec<i64>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version     INTEGER PRIMARY KEY,
            description TEXT NOT NULL,
            applied_at  INTEGER NOT NULL
        );",
    )?;
    let current = current_version(conn)?;
    let supported = migrations.last().map_or(0, |m| m.version);
    if current > supported {
        return Err(DbError::NewerSchema {
            found: current,
            supported,
        });
    }
    let mut applied = Vec::new();
    for m in migrations.iter().filter(|m| m.version > current) {
        let tx = conn.transaction()?;
        tx.execute_batch(&platform_sql(m.sql))?;
        tx.execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, ?2, ?3)",
            params![m.version, m.description, now_ms()],
        )?;
        tx.commit()?;
        tracing::info!(
            version = m.version,
            "applied database migration: {}",
            m.description
        );
        applied.push(m.version);
    }
    Ok(applied)
}

pub(crate) fn current_version(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .optional()?
        .flatten()
        .unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database made on Windows (path columns `COLLATE NOCASE`) is rebuilt case-sensitive
    /// when opened elsewhere, keeping its rows, child rows and indexes.
    #[cfg(not(windows))]
    #[test]
    fn a_windows_database_gets_case_sensitive_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forge.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY,
                     description TEXT NOT NULL, applied_at INTEGER NOT NULL);",
            )
            .unwrap();
            for m in MIGRATIONS {
                conn.execute_batch(m.sql).unwrap(); // as on Windows: NOCASE kept
                conn.execute(
                    "INSERT INTO schema_migrations VALUES (?1, ?2, 0)",
                    params![m.version, m.description],
                )
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO volumes(id, root, last_seen) VALUES (1, '/', 0);
                 INSERT INTO files(id, volume_id, path, path_lc, parent_path, name, name_lc,
                                   kind, media_kind, indexed_at)
                 VALUES (1, 1, '/p/IMG.jpg', '/p/img.jpg', '/p', 'IMG.jpg', 'img.jpg',
                         'file', 'image', 0);
                 INSERT INTO annotations(file_id, notes, updated_at) VALUES (1, 'kept', 0);
                 INSERT INTO index_roots(path, added_at) VALUES ('/p', 0);",
            )
            .unwrap();
        }
        let db = crate::Db::open(&path).unwrap();
        db.with_conn(|c| {
            let nocase: i64 = c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE sql LIKE '%COLLATE NOCASE%'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(nocase, 0);
            // `img.jpg` is another file now, and the old row and its notes are intact.
            c.execute(
                "INSERT INTO files(volume_id, path, path_lc, parent_path, name, name_lc,
                                   kind, media_kind, indexed_at)
                 VALUES (1, '/p/img.jpg', '/p/img.jpg', '/p', 'img.jpg', 'img.jpg',
                         'file', 'image', 0)",
                [],
            )?;
            c.execute(
                "INSERT INTO index_roots(path, added_at) VALUES ('/P', 0)",
                [],
            )?;
            let parent_index: i64 = c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'idx_files_parent'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(parent_index, 1);
            let keys: bool = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
            assert!(keys);
            Ok(())
        })
        .unwrap();
        assert_eq!(db.annotation(1).unwrap().notes.as_deref(), Some("kept"));
    }

    #[test]
    fn v2_clears_blank_notes_and_indexes_notes_on_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forge.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            migrate_with(&mut conn, &MIGRATIONS[..1]).unwrap();
            conn.execute_batch(
                r"INSERT INTO volumes(id, root, last_seen) VALUES (1, 'D:\', 0);
                 INSERT INTO files(id, volume_id, path, path_lc, parent_path, name, name_lc,
                                   kind, media_kind, indexed_at)
                 VALUES (1, 1, 'D:\a.jpg', 'd:\a.jpg', 'D:\', 'a.jpg', 'a.jpg', 'file', 'image', 0),
                        (2, 1, 'D:\b.jpg', 'd:\b.jpg', 'D:\', 'b.jpg', 'b.jpg', 'file', 'image', 0);
                 INSERT INTO annotations(file_id, notes, updated_at)
                 VALUES (1, 'keep me', 0), (2, '   ', 0);",
            )
            .unwrap();
            assert_eq!(current_version(&conn).unwrap(), 1);
        }

        let db = crate::Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), latest_version());
        assert_eq!(db.annotation(1).unwrap().notes.as_deref(), Some("keep me"));
        assert_eq!(db.annotation(2).unwrap().notes, None);
        let has_index: i64 = db
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type = 'index' AND name = 'idx_annotations_notes'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_index, 1);
        drop(db);

        // Reopening applies nothing new.
        let db = crate::Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), latest_version());
        let mut conn = Connection::open(&path).unwrap();
        assert!(migrate_with(&mut conn, MIGRATIONS).unwrap().is_empty());
        assert_eq!(db.annotation(1).unwrap().notes.as_deref(), Some("keep me"));
    }

    #[test]
    fn v4_upgrade_builds_fts_and_composite_indexes_for_existing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forge.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            migrate_with(&mut conn, &MIGRATIONS[..3]).unwrap();
            conn.execute_batch(
                "INSERT INTO volumes(id, root, last_seen) VALUES (1, '/', 0);
                 INSERT INTO files(id, volume_id, path, path_lc, parent_path, name, name_lc,
                                   ext, kind, media_kind, indexed_at, present)
                 VALUES (1, 1, '/p/Sunset_001.JPG', '/p/sunset_001.jpg', '/p', 'Sunset_001.JPG',
                         'sunset_001.jpg', 'jpg', 'file', 'image', 100, 1),
                        (2, 1, '/p/Ärger_Фото.CR3', '/p/ärger_фото.cr3', '/p', 'Ärger_Фото.CR3',
                         'ärger_фото.cr3', 'cr3', 'file', 'raw', 100, 1);",
            )
            .unwrap();
            assert_eq!(current_version(&conn).unwrap(), 3);
        }

        let db = crate::Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), latest_version());
        let opts = crate::SearchOptions::default();
        assert_eq!(db.search_str("name:sunset", &opts).unwrap().len(), 1);
        assert_eq!(db.search_str("name:ärger", &opts).unwrap().len(), 1);
        assert_eq!(db.search_str("name:фото", &opts).unwrap().len(), 1);
        assert_eq!(db.search_str("ext:jpg", &opts).unwrap().len(), 1);
        assert!(db.integrity_check().unwrap().is_empty());
    }

    #[test]
    fn crash_recovery_recreates_dropped_deferred_files_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forge.db");
        {
            let db = crate::Db::open(&path).unwrap();
            // Simulate a crash after BulkIndexGuard recorded deferred DDL and dropped indexes.
            db.with_conn(|c| {
                let indexes: Vec<(String, String)> = {
                    let mut stmt = c.prepare(
                        "SELECT name, sql FROM sqlite_master
                         WHERE type = 'index' AND tbl_name = 'files' AND sql IS NOT NULL",
                    )?;
                    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<_>>()?
                };
                assert!(indexes.len() >= 5);
                let ddls: Vec<String> = indexes.iter().map(|(_, s)| s.clone()).collect();
                let json = serde_json::to_string(&ddls)?;
                let tx = c.transaction()?;
                tx.execute(
                    "INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, 0)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![DEFERRED_FILES_DDL_KEY, json],
                )?;
                for (name, _) in &indexes {
                    tx.execute_batch(&format!("DROP INDEX IF EXISTS \"{name}\""))?;
                }
                tx.commit()?;
                let remaining: i64 = c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type = 'index' AND tbl_name = 'files' AND sql IS NOT NULL",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(remaining, 0);
                Ok(())
            })
            .unwrap();
        }

        // Reopening must replay all saved DDL and clear the internal settings marker.
        let db = crate::Db::open(&path).unwrap();
        db.with_conn(|c| {
            let restored: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'files' AND sql IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            assert!(restored >= 5, "expected restored indexes, got {restored}");
            let has_marker: i64 = c.query_row(
                "SELECT COUNT(*) FROM settings WHERE key = ?1",
                [DEFERRED_FILES_DDL_KEY],
                |r| r.get(0),
            )?;
            assert_eq!(has_marker, 0);
            Ok(())
        })
        .unwrap();
        assert!(db.integrity_check().unwrap().is_empty());
    }
}
