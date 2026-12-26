use rusqlite::{Connection, OptionalExtension, Result as SqlResult};
use std::path::Path;
use std::time::Duration;

/// Schema version stored in `PRAGMA user_version`.
///
/// 2 — `files` re-keyed on `(series, path)` (bd DAS-Backup-Manager-lc9).
/// 3 — `snapshot_targets` records which targets hold each snapshot
///     (bd DAS-Backup-Manager-gt0).
/// 4 — `backup_runs.snaps_created` / `snaps_sent` are NULL when the run could
///     not count them (bd DAS-Backup-Manager-6wt).
/// 5 — `coverage_state` / `coverage_baseline` / `coverage_accepted`: the
///     subvolume/target pairs the configuration scheduled at the last recorded
///     backup run, and dropped pairs until restored, gone or accepted
///     (bd DAS-Backup-Manager-sp78.1).
/// 6 — `backup_runs.bytes_sent` is NULL when the run could not measure it: a
///     run stopped while btrbk ran, a target read once and not twice
///     (bd DAS-Backup-Manager-3lpr).
/// 7 — `coverage_baseline.subvol_uuid`: the pair's subvolume by its own btrfs
///     UUID, so a rename is followed (bd DAS-Backup-Manager-sp78.5). NULL on
///     a row an earlier binary wrote.
/// 8 — `coverage_baseline.volume_uuid`: the pair's source volume by its
///     filesystem UUID, so a moved mount path is followed (bd
///     DAS-Backup-Manager-sp78.6). NULL on a row an earlier binary wrote.
/// 9 — `raid_accepted`: the `btrdasd raid accept` log (bd
///     DAS-Backup-Manager-su1b.11), made by `CREATE TABLE IF NOT EXISTS`.
pub const SCHEMA_VERSION: i64 = 9;

/// Series key for a snapshot: its `name` and `source` joined by US (0x1f).
///
/// US is used rather than a printable separator because it cannot occur in a
/// subvolume name or a source label, so the key is unambiguous without escaping.
pub fn series_key(name: &str, source: &str) -> String {
    let mut key = String::with_capacity(name.len() + source.len() + 1);
    key.push_str(name);
    key.push(SERIES_SEP);
    key.push_str(source);
    key
}

/// Separator between a series' name and source. US (0x1f) cannot occur in a
/// subvolume name or source label, so the key needs no escaping.
pub const SERIES_SEP: char = '\u{1f}';

/// Where the index database is unless the configuration says otherwise
/// (`[general].db_path`), and what every `--db` defaults to. One place, so the
/// coverage report can tell when its accept line must name another.
pub const DEFAULT_DB_PATH: &str = "/var/lib/das-backup/backup-index.db";

/// The `backup_runs` columns. `SCHEMA_SQL` creates a new table from them and
/// the migration rebuilds an old one from them, so the two cannot drift apart.
macro_rules! backup_runs_columns {
    () => {
        "
    id              INTEGER PRIMARY KEY,
    timestamp       INTEGER NOT NULL,
    success         INTEGER NOT NULL DEFAULT 0,
    mode            TEXT NOT NULL DEFAULT 'incremental',
    -- NULL when the run could not count them, never a number: a 0 reads as
    -- nothing done, and a -1 is a sentinel every reader would have to know
    -- (bd DAS-Backup-Manager-6wt).
    snaps_created   INTEGER CHECK (snaps_created >= 0),
    snaps_sent      INTEGER CHECK (snaps_sent >= 0),
    -- NULL when the run could not measure it, for the same reason
    -- (bd DAS-Backup-Manager-3lpr).
    bytes_sent      INTEGER CHECK (bytes_sent >= 0),
    duration_secs   INTEGER NOT NULL DEFAULT 0,
    errors          TEXT NOT NULL DEFAULT ''
"
    };
}

/// Every `backup_runs` column, in order — the same in schemas 3 to 6.
const BACKUP_RUNS_COLUMNS: [&str; 9] = [
    "id",
    "timestamp",
    "success",
    "mode",
    "snaps_created",
    "snaps_sent",
    "bytes_sent",
    "duration_secs",
    "errors",
];

/// The current `backup_runs`, built beside the old one by the migration.
const BACKUP_RUNS_NEW_TABLE: &str = concat!(
    "CREATE TABLE backup_runs_new (",
    backup_runs_columns!(),
    ");"
);

const SCHEMA_SQL: &str = concat!(
    r#"
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS snapshots (
    id      INTEGER PRIMARY KEY,
    name    TEXT NOT NULL,
    ts      TEXT NOT NULL,
    source  TEXT NOT NULL,
    path    TEXT NOT NULL UNIQUE,
    indexed_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    id     INTEGER PRIMARY KEY,
    -- Subvolume series this file belongs to: snapshot name + source, joined by
    -- US (0x1f). `path` is relative to the snapshot root, so it is NOT unique on
    -- its own — the same relative path occurs in many subvolumes and keying on
    -- it alone collapsed them into one row whose size/mtime were overwritten by
    -- whichever series was indexed last (bd DAS-Backup-Manager-lc9).
    series TEXT NOT NULL DEFAULT '',
    path   TEXT NOT NULL,
    name   TEXT NOT NULL,
    size   INTEGER NOT NULL DEFAULT 0,
    mtime  INTEGER NOT NULL DEFAULT 0,
    type   INTEGER NOT NULL DEFAULT 0
);

-- NOTE: idx_files_series_path is created by `Database::migrate`, NOT here.
-- On a pre-v2 database `CREATE TABLE IF NOT EXISTS files` is a no-op, so the
-- `series` column does not exist yet and indexing it here fails the whole batch
-- before the migration can add it.

CREATE TABLE IF NOT EXISTS spans (
    file_id    INTEGER NOT NULL REFERENCES files(id),
    first_snap INTEGER NOT NULL REFERENCES snapshots(id),
    last_snap  INTEGER NOT NULL REFERENCES snapshots(id),
    PRIMARY KEY (file_id, first_snap)
);

CREATE INDEX IF NOT EXISTS idx_spans_last ON spans(last_snap);

-- Which backup targets hold a copy of each snapshot.
--
-- A snapshot replicated to several targets is ONE logical snapshot, and
-- `discover_snapshots` dedups on (source, name, ts) so it is indexed once —
-- always under whichever target is walked first, i.e. the primary. Without this
-- table the index cannot say a copy exists anywhere else, so in the disaster the
-- recovery drives exist for (primary array gone) search could name the snapshot
-- holding a file but only ever point at an unreachable path
-- (bd DAS-Backup-Manager-gt0).
--
-- Presence is NOT derivable: the recovery targets keep daily=7 only, against the
-- primary's daily/weekly/monthly/yearly, so they hold a subset — 295 snapshot
-- directories against 730 as measured 2026-08-25.
CREATE TABLE IF NOT EXISTS snapshot_targets (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    target_root TEXT NOT NULL,
    path        TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, target_root)
);

CREATE INDEX IF NOT EXISTS idx_snapshot_targets_snap
    ON snapshot_targets(snapshot_id);

-- Performance indexes for common query patterns
CREATE INDEX IF NOT EXISTS idx_snapshots_source_name ON snapshots(source, name);
CREATE INDEX IF NOT EXISTS idx_snapshots_ts ON snapshots(ts);
CREATE INDEX IF NOT EXISTS idx_spans_file_id ON spans(file_id);
CREATE INDEX IF NOT EXISTS idx_files_name ON files(name);

CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
    name, path, content=files, content_rowid=id
);

CREATE TRIGGER IF NOT EXISTS files_ai AFTER INSERT ON files BEGIN
    INSERT INTO files_fts(rowid, name, path) VALUES (new.id, new.name, new.path);
END;
CREATE TRIGGER IF NOT EXISTS files_ad AFTER DELETE ON files BEGIN
    INSERT INTO files_fts(files_fts, rowid, name, path) VALUES('delete', old.id, old.name, old.path);
END;
CREATE TRIGGER IF NOT EXISTS files_au AFTER UPDATE ON files BEGIN
    INSERT INTO files_fts(files_fts, rowid, name, path) VALUES('delete', old.id, old.name, old.path);
    INSERT INTO files_fts(rowid, name, path) VALUES (new.id, new.name, new.path);
END;

-- Backup run history
CREATE TABLE IF NOT EXISTS backup_runs ("#,
    backup_runs_columns!(),
    r#");

CREATE INDEX IF NOT EXISTS idx_backup_runs_ts ON backup_runs(timestamp);

-- Target disk usage tracking
CREATE TABLE IF NOT EXISTS target_usage (
    id              INTEGER PRIMARY KEY,
    timestamp       INTEGER NOT NULL,
    target_label    TEXT NOT NULL,
    total_bytes     INTEGER NOT NULL DEFAULT 0,
    used_bytes      INTEGER NOT NULL DEFAULT 0,
    snapshot_count  INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_target_usage_label_ts ON target_usage(target_label, timestamp);
"#
);

/// The schema-5 tables: what the configuration scheduled to be backed up, run
/// over run (`coverage`, bd DAS-Backup-Manager-sp78.1). Run after
/// [`SCHEMA_SQL`], which is schema 4's unchanged, so a schema-4 binary opening
/// a schema-5 database runs exactly what it always ran and never sees these.
const COVERAGE_SQL: &str = r#"
-- No row = no baseline yet. A row with zero baseline rows = a real, empty one.
CREATE TABLE IF NOT EXISTS coverage_state (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    first_recorded TEXT NOT NULL,          -- YYYY-MM-DD of the first recorded check
    last_recorded  TEXT NOT NULL,          -- YYYY-MM-DD of the latest
    checks         INTEGER NOT NULL CHECK (checks >= 1)
);

CREATE TABLE IF NOT EXISTS coverage_baseline (
    volume          TEXT NOT NULL,
    subvolume       TEXT NOT NULL,         -- '.' = top level
    target          TEXT NOT NULL,         -- target label
    target_identity TEXT,                  -- mount_uuid, else first serial; NULL = none
    source_label    TEXT NOT NULL,         -- wording and -adopted detection only, never a key
    first_covered   TEXT NOT NULL,
    last_covered    TEXT NOT NULL,         -- last date the pair was intended
    dropped_since   TEXT,                  -- NULL = covered
    dropped_checks  INTEGER NOT NULL DEFAULT 0 CHECK (dropped_checks >= 0),
    drop_rule       TEXT,                  -- the last "why:" text
    subvol_uuid     TEXT,                  -- the subvolume's own btrfs UUID; NULL = not known
    volume_uuid     TEXT,                  -- the volume's filesystem UUID; NULL = not known
    PRIMARY KEY (volume, subvolume, target),
    CHECK ((dropped_since IS NULL) = (drop_rule IS NULL)),
    CHECK ((dropped_since IS NULL) = (dropped_checks = 0))
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS coverage_accepted (
    id            INTEGER PRIMARY KEY,
    volume        TEXT NOT NULL,
    subvolume     TEXT NOT NULL,
    target        TEXT NOT NULL,
    drop_rule     TEXT NOT NULL,
    dropped_since TEXT NOT NULL,
    accepted_at   TEXT NOT NULL            -- RFC 3339 UTC
);
"#;

/// The `btrdasd raid accept` log (schema 9, bd DAS-Backup-Manager-su1b.11):
/// one row per accept, never changed after.
const RAID_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS raid_accepted (
    id            INTEGER PRIMARY KEY,
    accepted_at   INTEGER NOT NULL,        -- Unix seconds
    target        TEXT NOT NULL,           -- target label
    fsid          TEXT NOT NULL,
    accepted      TEXT NOT NULL,           -- '<devid> <dev_uuid>', comma-separated
    rejected      TEXT NOT NULL,           -- the members given up, the same way
    period_since  INTEGER NOT NULL,        -- the period given up
    period_last   INTEGER NOT NULL
);
"#;

/// Every table this schema has: schema 4's, the coverage tables, the RAID
/// accept log.
fn create_tables(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(COVERAGE_SQL)?;
    conn.execute_batch(RAID_SQL)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub id: i64,
    pub name: String,
    pub ts: String,
    pub source: String,
    pub path: String,
    pub indexed_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub name: String,
    pub size: i64,
    pub mtime: i64,
    pub file_type: i32,
}

#[derive(Debug, Clone)]
pub struct DbStats {
    pub snapshot_count: i64,
    pub file_count: i64,
    pub span_count: i64,
    pub db_size: i64,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub path: String,
    pub name: String,
    pub size: i64,
    pub mtime: i64,
    pub first_snap: String,
    pub last_snap: String,
}

pub struct Database {
    pub conn: Connection,
}

impl Database {
    pub fn open<P: AsRef<Path>>(path: P) -> SqlResult<Self> {
        owner_only(path.as_ref()).map_err(|e| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!(
                    "cannot make {} readable by its owner only: {e}",
                    path.as_ref().display()
                )),
            )
        })?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.pragma_update(None, "journal_mode", "wal")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Reduce cold-cache latency on multi-GB indices: mmap a generous
        // 4 GiB window so SQLite reads via the kernel page cache (shared
        // with the next opener) and bump the per-connection page cache
        // to 256 MiB so b-tree walks don't thrash on small queries.
        // negative cache_size = KiB, so -262144 = 256 MiB.
        // See DAS-Backup-Manager-aem.
        conn.pragma_update(None, "mmap_size", 4_294_967_296i64)?;
        conn.pragma_update(None, "cache_size", -262_144i64)?;
        create_tables(&conn)?;
        Self::migrate(&conn)?;
        Ok(Database { conn })
    }

    /// Bring a pre-existing database up to `SCHEMA_VERSION`.
    ///
    /// `CREATE TABLE IF NOT EXISTS` silently does nothing on a database that
    /// already has the table, so a schema change to an existing column set has to
    /// be applied explicitly here or it never lands.
    ///
    /// v0/v1 -> v2 adds `files.series` and re-keys the unique index. Existing rows
    /// get `series = ''`, which reproduces the old `UNIQUE(path)` behaviour exactly
    /// — the migration makes the schema correct, it does not repair the data. Only
    /// re-indexing populates real series values (`btrdasd reindex --rebuild`).
    fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        let has_series: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('files') WHERE name = 'series'")?
            .exists([])?;
        if !has_series {
            conn.execute_batch("ALTER TABLE files ADD COLUMN series TEXT NOT NULL DEFAULT '';")?;
        }
        // Idempotent, and correct for both paths: a fresh database created by
        // SCHEMA_SQL already has the column but not yet the index.
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_files_path;
             CREATE UNIQUE INDEX IF NOT EXISTS idx_files_series_path ON files(series, path);",
        )?;
        // v2 -> v3: snapshot_targets. CREATE TABLE IF NOT EXISTS in SCHEMA_SQL
        // already made it, so nothing to add here — but the stamp must advance,
        // and existing rows carry no presence until the next walk records it.
        // v3 -> v4: an unknown run count can be stored, as NULL.
        // v5 -> v6: so can an unknown byte count — the same rebuild.
        Self::migrate_backup_runs_nullable(conn)?;
        // v6 -> v7: coverage_baseline.subvol_uuid. COVERAGE_SQL made it on a
        // new table; an older one gets it here, idempotent by the column.
        Self::add_coverage_column(conn, "subvol_uuid")?;
        // v7 -> v8: coverage_baseline.volume_uuid, the same way.
        Self::add_coverage_column(conn, "volume_uuid")?;
        // v8 -> v9: raid_accepted, made by RAID_SQL's IF NOT EXISTS.
        // v4 -> v5: coverage_* tables, made by COVERAGE_SQL's IF NOT EXISTS;
        // the stamp advances below. An older database re-runs the steps above,
        // each idempotent by the table's shape. An older binary on a newer
        // database returns at its own `version >= N` and never touches what
        // it does not know.
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    }

    /// Add a nullable TEXT column to `coverage_baseline` when an older table
    /// lacks it. Existing rows read NULL, which every reader treats as "not
    /// known", never as a match.
    fn add_coverage_column(conn: &Connection, column: &str) -> Result<(), rusqlite::Error> {
        let present = conn
            .prepare("SELECT 1 FROM pragma_table_info('coverage_baseline') WHERE name = ?1")?
            .exists([column])?;
        if !present {
            conn.execute_batch(&format!(
                "ALTER TABLE coverage_baseline ADD COLUMN {column} TEXT;"
            ))?;
        }
        Ok(())
    }

    /// Schema 3 → 4 and 5 → 6: make `backup_runs.snaps_created` / `snaps_sent`
    /// (bd DAS-Backup-Manager-6wt) and `bytes_sent` (bd DAS-Backup-Manager-3lpr)
    /// nullable, so a count or size a run could not take is stored as NULL
    /// rather than refused or recorded as 0. A v3 table takes both in one
    /// rebuild; a v4/v5 one only the second.
    ///
    /// SQLite cannot drop NOT NULL from a column in place, so the table is
    /// rebuilt the way SQLite documents ("Making Other Kinds Of Table Schema
    /// Changes", lang_altertable.html): create the new table, copy every row
    /// with its id, drop the old one, rename the new one, recreate the old
    /// one's indexes and triggers. One IMMEDIATE transaction: a failure
    /// anywhere leaves the v3 table exactly as it was, and a second process
    /// opening the database at the same moment waits, then finds it done.
    ///
    /// Only `backup_runs` is touched, so the cost does not grow with the
    /// content index. Every value is copied as it was except a negative count
    /// or size, which is no measurement — only the "unknown" sentinel — and
    /// becomes NULL. A stored 0 stays 0: the migration cannot tell a measured
    /// nothing from an old unknown.
    ///
    /// Idempotent by the table's shape, not by the stamp: a table whose counts
    /// and size are already nullable is left alone whatever the stamp says (a crash
    /// between this commit and the stamp, or `rebuild_content_tables` resetting
    /// it). Refuses, changing nothing, to rebuild a table another table
    /// references — the DROP would cascade into or break those rows; nothing
    /// in this schema references it — or one with a column schema 3 never
    /// had, whose data the copy would lose.
    fn migrate_backup_runs_nullable(conn: &Connection) -> Result<(), rusqlite::Error> {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let not_null = tx
            .prepare(
                "SELECT 1 FROM pragma_table_info('backup_runs')
                 WHERE name IN ('snaps_created', 'snaps_sent', 'bytes_sent')
                   AND \"notnull\" = 1",
            )?
            .exists([])?;
        if !not_null {
            return Ok(());
        }
        let columns: Vec<String> = tx
            .prepare("SELECT name FROM pragma_table_info('backup_runs') ORDER BY cid")?
            .query_map([], |r| r.get(0))?
            .collect::<SqlResult<_>>()?;
        if columns != BACKUP_RUNS_COLUMNS {
            return Err(migration_refused(format!(
                "it has the columns ({}), not schema 3's ({}); \
                 rebuilding it would lose the ones schema {SCHEMA_VERSION} does not have",
                columns.join(", "),
                BACKUP_RUNS_COLUMNS.join(", ")
            )));
        }
        let referencing: Vec<String> = tx
            .prepare(
                "SELECT DISTINCT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f
                 WHERE m.type = 'table' AND f.\"table\" = 'backup_runs' COLLATE NOCASE
                 ORDER BY m.name",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<SqlResult<_>>()?;
        if !referencing.is_empty() {
            return Err(migration_refused(format!(
                "table(s) {} reference it, and rebuilding it would cascade into \
                 or break their rows",
                referencing.join(", ")
            )));
        }
        // What DROP TABLE takes with it, to put back on the new table.
        let dependents: Vec<String> = tx
            .prepare(
                "SELECT sql FROM sqlite_master
                 WHERE tbl_name = 'backup_runs' AND type IN ('index', 'trigger')
                   AND sql IS NOT NULL",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<SqlResult<_>>()?;

        tx.execute_batch(BACKUP_RUNS_NEW_TABLE)?;
        let copied = tx.execute(
            "INSERT INTO backup_runs_new (id, timestamp, success, mode, snaps_created,
                 snaps_sent, bytes_sent, duration_secs, errors)
             SELECT id, timestamp, success, mode,
                    CASE WHEN snaps_created >= 0 THEN snaps_created END,
                    CASE WHEN snaps_sent >= 0 THEN snaps_sent END,
                    CASE WHEN bytes_sent >= 0 THEN bytes_sent END,
                    duration_secs, errors
             FROM backup_runs",
            [],
        )?;
        let total: i64 = tx.query_row("SELECT COUNT(*) FROM backup_runs", [], |r| r.get(0))?;
        if copied as i64 != total {
            return Err(migration_refused(format!(
                "copied {copied} of its {total} rows"
            )));
        }
        tx.execute_batch("DROP TABLE backup_runs;")?;
        // Between the DROP and the rename, a view naming backup_runs names
        // nothing, and the current rename rules re-check every view and fail
        // ("error in view …: no such table"). The legacy rules do not, and the
        // view names the right table again once the rename is done.
        let legacy: bool = tx.pragma_query_value(None, "legacy_alter_table", |r| r.get(0))?;
        tx.pragma_update(None, "legacy_alter_table", true)?;
        let renamed = tx.execute_batch("ALTER TABLE backup_runs_new RENAME TO backup_runs;");
        tx.pragma_update(None, "legacy_alter_table", legacy)?;
        renamed?;
        for sql in &dependents {
            tx.execute_batch(sql)?;
        }
        tx.commit()
    }

    pub fn insert_snapshot(
        &self,
        name: &str,
        ts: &str,
        source: &str,
        path: &str,
    ) -> SqlResult<i64> {
        let indexed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before UNIX epoch")
            .as_secs() as i64;
        self.conn.execute(
            "INSERT INTO snapshots (name, ts, source, path, indexed_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![name, ts, source, path, indexed_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn snapshot_exists(&self, path: &str) -> SqlResult<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM snapshots WHERE path = ?1",
            [path],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Check if a snapshot with the given (source, name, ts) triple already
    /// exists in the database.  This is mount-path-agnostic — it prevents
    /// duplicate indexing when the same snapshot is accessed via different
    /// mount points (e.g. bind mount `/mnt/backup-<label>` vs udisks2
    /// `/run/media/<user>/<fs-label>`).
    pub fn snapshot_exists_by_key(&self, source: &str, name: &str, ts: &str) -> SqlResult<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM snapshots WHERE source = ?1 AND name = ?2 AND ts = ?3",
            rusqlite::params![source, name, ts],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn get_snapshot(&self, path: &str) -> SqlResult<Option<Snapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, ts, source, path, indexed_at FROM snapshots WHERE path = ?1",
        )?;
        let mut rows = stmt.query_map([path], |row| {
            Ok(Snapshot {
                id: row.get(0)?,
                name: row.get(1)?,
                ts: row.get(2)?,
                source: row.get(3)?,
                path: row.get(4)?,
                indexed_at: row.get(5)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    pub fn get_snapshot_by_id(&self, id: i64) -> SqlResult<Snapshot> {
        self.conn.query_row(
            "SELECT id, name, ts, source, path, indexed_at FROM snapshots WHERE id = ?1",
            [id],
            |row| {
                Ok(Snapshot {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    ts: row.get(2)?,
                    source: row.get(3)?,
                    path: row.get(4)?,
                    indexed_at: row.get(5)?,
                })
            },
        )
    }

    /// Get just the filesystem path for a snapshot by ID.
    pub fn snapshot_path_by_id(&self, id: i64) -> SqlResult<Option<String>> {
        self.conn
            .query_row("SELECT path FROM snapshots WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
    }

    pub fn list_snapshots(&self) -> SqlResult<Vec<Snapshot>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, ts, source, path, indexed_at FROM snapshots ORDER BY ts")?;
        let rows = stmt.query_map([], |row| {
            Ok(Snapshot {
                id: row.get(0)?,
                name: row.get(1)?,
                ts: row.get(2)?,
                source: row.get(3)?,
                path: row.get(4)?,
                indexed_at: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    pub fn upsert_file(
        &self,
        series: &str,
        path: &str,
        name: &str,
        size: i64,
        mtime: i64,
        file_type: i32,
    ) -> SqlResult<i64> {
        if let Some(existing) = self.get_file(series, path)? {
            if existing.size != size || existing.mtime != mtime {
                self.conn.execute(
                    "UPDATE files SET size = ?1, mtime = ?2 WHERE id = ?3",
                    rusqlite::params![size, mtime, existing.id],
                )?;
            }
            return Ok(existing.id);
        }
        self.conn.execute(
            "INSERT INTO files (series, path, name, size, mtime, type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![series, path, name, size, mtime, file_type],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_file(&self, series: &str, path: &str) -> SqlResult<Option<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, name, size, mtime, type FROM files
             WHERE series = ?1 AND path = ?2",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![series, path], |row| {
            Ok(FileRecord {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                size: row.get(3)?,
                mtime: row.get(4)?,
                file_type: row.get(5)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    pub fn insert_span(&self, file_id: i64, first_snap: i64, last_snap: i64) -> SqlResult<()> {
        self.conn.execute(
            "INSERT INTO spans (file_id, first_snap, last_snap) VALUES (?1, ?2, ?3)",
            rusqlite::params![file_id, first_snap, last_snap],
        )?;
        Ok(())
    }

    pub fn extend_span(
        &self,
        file_id: i64,
        prev_snap_id: i64,
        new_snap_id: i64,
    ) -> SqlResult<bool> {
        let rows = self.conn.execute(
            "UPDATE spans SET last_snap = ?1 WHERE file_id = ?2 AND last_snap = ?3",
            rusqlite::params![new_snap_id, file_id, prev_snap_id],
        )?;
        Ok(rows > 0)
    }

    /// Files present in `snap_id`, resolved from the span index.
    ///
    /// # Why the `snapshots` self-join is load-bearing
    ///
    /// A span is `(file_id, first_snap, last_snap)` — an *id range*. Snapshot ids
    /// are allocated globally in indexing order, so every source's snapshots are
    /// interleaved in id space. Matching on the range alone therefore claims a file
    /// is present in every snapshot whose id falls in the window, **across unrelated
    /// subvolumes**: before `bd DAS-Backup-Manager-5uq` this reported a
    /// `cloudflare-manager` project snapshot as containing Stephen King audiobooks,
    /// with a file count of 3,637,016 for a project of a few hundred files.
    ///
    /// Constraining `(name, source)` of the span's `first_snap` to equal the target
    /// snapshot's restores correctness. Deriving the series from `first_snap` is
    /// sound because spans are series-coherent by construction — verified against
    /// the production index, 0 of 85,038,167 spans had endpoints in different series.
    pub fn get_files_in_snapshot(&self, snap_id: i64) -> SqlResult<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.path, f.name, f.size, f.mtime, f.type
             FROM files f
             JOIN spans s ON s.file_id = f.id
             JOIN snapshots fs ON fs.id = s.first_snap
             JOIN snapshots tgt ON tgt.id = ?1
             WHERE s.first_snap <= ?1 AND s.last_snap >= ?1
               AND fs.name = tgt.name AND fs.source = tgt.source",
        )?;
        let rows = stmt.query_map([snap_id], |row| {
            Ok(FileRecord {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                size: row.get(3)?,
                mtime: row.get(4)?,
                file_type: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Paginated version of `get_files_in_snapshot` with LIMIT and OFFSET.
    pub fn get_files_in_snapshot_paged(
        &self,
        snap_id: i64,
        limit: i64,
        offset: i64,
    ) -> SqlResult<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.path, f.name, f.size, f.mtime, f.type
             FROM files f
             JOIN spans s ON s.file_id = f.id
             JOIN snapshots fs ON fs.id = s.first_snap
             JOIN snapshots tgt ON tgt.id = ?1
             WHERE s.first_snap <= ?1 AND s.last_snap >= ?1
               AND fs.name = tgt.name AND fs.source = tgt.source
             ORDER BY f.path
             LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt.query_map(rusqlite::params![snap_id, limit, offset], |row| {
            Ok(FileRecord {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                size: row.get(3)?,
                mtime: row.get(4)?,
                file_type: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Count files in a snapshot (for pagination metadata).
    pub fn count_files_in_snapshot(&self, snap_id: i64) -> SqlResult<i64> {
        self.conn.query_row(
            "SELECT COUNT(DISTINCT f.id)
             FROM files f
             JOIN spans s ON s.file_id = f.id
             JOIN snapshots fs ON fs.id = s.first_snap
             JOIN snapshots tgt ON tgt.id = ?1
             WHERE s.first_snap <= ?1 AND s.last_snap >= ?1
               AND fs.name = tgt.name AND fs.source = tgt.source",
            [snap_id],
            |row| row.get(0),
        )
    }

    pub fn get_stats(&self) -> SqlResult<DbStats> {
        Ok(DbStats {
            snapshot_count: self
                .conn
                .query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))?,
            file_count: self
                .conn
                .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?,
            span_count: self
                .conn
                .query_row("SELECT COUNT(*) FROM spans", [], |r| r.get(0))?,
            db_size: self.conn.query_row(
                "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
                [],
                |r| r.get(0),
            )?,
        })
    }

    pub fn list_files_in_snapshot(&self, snapshot_pattern: &str) -> SqlResult<Vec<FileRecord>> {
        let snap_id: i64 = self.conn.query_row(
            "SELECT id FROM snapshots WHERE path = ?1 OR (name || '.' || ts) = ?1 OR path LIKE '%/' || ?1",
            [snapshot_pattern],
            |row| row.get(0),
        )?;
        self.get_files_in_snapshot(snap_id)
    }

    pub fn search(&self, query: &str, limit: i64) -> SqlResult<Vec<SearchResult>> {
        // Wrap bare terms in quotes so FTS5 treats punctuation (dots, hyphens) as literals.
        // Preserve explicit FTS5 syntax: prefix wildcard (*), column filters (:), boolean ops.
        let fts_query = if query.contains('*') || query.contains(':') || query.contains('"') {
            query.to_string()
        } else {
            format!("\"{}\"", query)
        };
        let mut stmt = self.conn.prepare(
            "SELECT f.path, f.name, f.size, f.mtime,
                    s1.name || '.' || s1.ts AS first_snap,
                    s2.name || '.' || s2.ts AS last_snap
             FROM files_fts
             JOIN files f ON f.id = files_fts.rowid
             JOIN spans sp ON sp.file_id = f.id
             JOIN snapshots s1 ON s1.id = sp.first_snap
             JOIN snapshots s2 ON s2.id = sp.last_snap
             WHERE files_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![fts_query, limit], |row| {
            Ok(SearchResult {
                path: row.get(0)?,
                name: row.get(1)?,
                size: row.get(2)?,
                mtime: row.get(3)?,
                first_snap: row.get(4)?,
                last_snap: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Drop and recreate the content tables, leaving history intact.
    ///
    /// Removes `snapshots`, `files`, `spans` and the `files_fts` index, then
    /// recreates them at the current `SCHEMA_VERSION`. `backup_runs`,
    /// `target_usage` and the `coverage_*` tables are deliberately preserved —
    /// they are operational history, not derived content, and cannot be
    /// reconstructed by re-walking.
    ///
    /// This is the only repair for two defects that a migration cannot fix in
    /// place, because both are properties of rows already written:
    ///
    /// * `bd DAS-Backup-Manager-opd` — spans whose endpoints name snapshots that
    ///   no longer exist. `PRAGMA foreign_keys` is ON, so these cannot be rewritten
    ///   at all; only discarding and re-deriving them clears the violation.
    /// * `bd DAS-Backup-Manager-lc9` — `files.series` is empty on every row
    ///   migrated from v1, since the series of an already-collapsed row cannot be
    ///   recovered. Only re-indexing populates it.
    ///
    /// The caller is responsible for re-walking the targets afterwards; on its own
    /// this leaves an empty index.
    pub fn rebuild_content_tables(&self) -> SqlResult<()> {
        self.conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TRIGGER IF EXISTS files_ai;
             DROP TRIGGER IF EXISTS files_ad;
             DROP TRIGGER IF EXISTS files_au;
             DROP TABLE IF EXISTS files_fts;
             DROP TABLE IF EXISTS spans;
             DROP TABLE IF EXISTS files;
             DROP TABLE IF EXISTS snapshots;
             PRAGMA foreign_keys = ON;",
        )?;
        create_tables(&self.conn)?;
        // Reset the stamp so migrate() re-creates the indexes it owns.
        self.conn.pragma_update(None, "user_version", 0i64)?;
        Self::migrate(&self.conn)?;
        Ok(())
    }

    /// Delete spans whose endpoints name snapshots that do not exist, and any
    /// files left with no spans.
    ///
    /// # Why these rows are safe to delete
    ///
    /// A span referencing a missing snapshot is unreachable, not merely untidy:
    /// since `bd DAS-Backup-Manager-5uq` the read path joins `snapshots` on
    /// `first_snap`, so a dangling start matches nothing and the row can never
    /// appear in a listing. It is also a live FOREIGN KEY violation — with
    /// `foreign_keys=ON` such a row cannot be rewritten at all, which is what
    /// aborted `reconcile` minutes into a pass (`bd DAS-Backup-Manager-opd`).
    ///
    /// The production index holds ~15M of them, from an event that predates any
    /// of this work (identical counts in a backup taken before the first change).
    /// A full re-index would also clear them but is impractical at this scale:
    /// `get_files_in_snapshot` drives off `idx_spans_last (last_snap >= ?)`, whose
    /// scanned fraction grows with the id space, so rebuilding 1300 snapshots
    /// back-to-back degrades quadratically — measured at ~670 files/min against
    /// 16.8M rows.
    ///
    /// One transaction, so a partial repair cannot leave a half-consistent index.
    pub fn delete_dangling_spans(&self) -> SqlResult<(usize, usize)> {
        let tx = self.conn.unchecked_transaction()?;
        let spans = tx.execute(
            "DELETE FROM spans
             WHERE NOT EXISTS (SELECT 1 FROM snapshots n WHERE n.id = spans.first_snap)
                OR NOT EXISTS (SELECT 1 FROM snapshots n WHERE n.id = spans.last_snap)",
            [],
        )?;
        let files = tx.execute(
            "DELETE FROM files
             WHERE NOT EXISTS (SELECT 1 FROM spans WHERE spans.file_id = files.id)",
            [],
        )?;
        tx.commit()?;
        Ok((spans, files))
    }

    /// Files present in `snap_id`, for a caller that already knows the series.
    ///
    /// # Why this exists alongside `get_files_in_snapshot`
    ///
    /// The indexer pre-fetches the previous snapshot's entire file set on every
    /// snapshot it walks. Doing that through `get_files_in_snapshot` drives off
    /// `idx_spans_last (last_snap >= ?)`, whose scanned fraction grows with the id
    /// space — fine when a handful of snapshots are indexed per night, quadratic
    /// when a rebuild walks hundreds back to back. Measured at 670 files/min by
    /// 4.3M rows (`bd DAS-Backup-Manager-3sa`).
    ///
    /// Passing the series lets SQLite narrow on `idx_files_series_path` FIRST and
    /// then check each candidate's spans by primary key, so the cost tracks the
    /// size of the one series rather than the whole table.
    ///
    /// Requires `files.series` to be populated, which is true for anything this
    /// binary indexed and for every row after a rebuild, but NOT for rows migrated
    /// from schema v1 (they carry `''`, since the series of an already-collapsed
    /// row cannot be recovered). On such rows this correctly returns nothing and
    /// the file is re-indexed under its real series — which is the migration, not
    /// a bug. The read path deliberately still uses `get_files_in_snapshot`, whose
    /// span-derived scoping works on mixed data.
    pub fn get_files_in_series_snapshot(
        &self,
        series: &str,
        snap_id: i64,
    ) -> SqlResult<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.path, f.name, f.size, f.mtime, f.type
             FROM files f
             WHERE f.series = ?1
               AND EXISTS (SELECT 1 FROM spans s
                           WHERE s.file_id = f.id
                             AND s.first_snap <= ?2 AND s.last_snap >= ?2)",
        )?;
        let rows = stmt.query_map(rusqlite::params![series, snap_id], |row| {
            Ok(FileRecord {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                size: row.get(3)?,
                mtime: row.get(4)?,
                file_type: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Record that `target_root` holds a copy of `snapshot_id` at `path`.
    ///
    /// Idempotent — re-walking a target refreshes the path rather than failing.
    pub fn record_snapshot_target(
        &self,
        snapshot_id: i64,
        target_root: &str,
        path: &str,
    ) -> SqlResult<()> {
        self.conn.execute(
            "INSERT INTO snapshot_targets(snapshot_id, target_root, path)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(snapshot_id, target_root) DO UPDATE SET path = excluded.path",
            rusqlite::params![snapshot_id, target_root, path],
        )?;
        Ok(())
    }

    /// Every target holding a copy of `snapshot_id`, as `(target_root, path)`.
    pub fn targets_for_snapshot(&self, snapshot_id: i64) -> SqlResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT target_root, path FROM snapshot_targets
             WHERE snapshot_id = ?1 ORDER BY target_root",
        )?;
        let rows = stmt.query_map([snapshot_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Forget the copies of `snapshot_id` at `gone` paths, keeping the
    /// snapshot and its files. `repoint` becomes the snapshot's own path:
    /// `reconcile::plan_reconcile` judges a path on a target by itself, so a
    /// row left naming a deleted copy would be pruned on the next walk with
    /// the records of the copies that remain
    /// (bd DAS-Backup-Manager-eg4j.27).
    pub fn drop_snapshot_copies(
        &self,
        snapshot_id: i64,
        gone: &[String],
        repoint: Option<&str>,
    ) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        for path in gone {
            tx.execute(
                "DELETE FROM snapshot_targets WHERE snapshot_id = ?1 AND path = ?2",
                rusqlite::params![snapshot_id, path],
            )?;
        }
        if let Some(to) = repoint {
            tx.execute(
                "UPDATE snapshots SET path = ?2 WHERE id = ?1",
                rusqlite::params![snapshot_id, to],
            )?;
        }
        tx.commit()
    }

    /// A path of `snapshot_id` that exists on this machine: the preferred
    /// target's copy first (a recovery drive's own, `prefer_root`), then the
    /// primary path the snapshot was indexed from, then every other recorded
    /// copy in `target_root` order. `None` when nothing exists or the id is
    /// unknown. `exists` is the probe (a seam for the tests): the real caller
    /// passes `Path::is_dir`.
    pub fn snapshot_path_present(
        &self,
        snapshot_id: i64,
        prefer_root: Option<&str>,
        exists: &dyn Fn(&Path) -> bool,
    ) -> SqlResult<Option<String>> {
        let Some(primary) = self.snapshot_path_by_id(snapshot_id)? else {
            return Ok(None);
        };
        let copies = self.targets_for_snapshot(snapshot_id)?;
        if let Some(root) = prefer_root
            && let Some((_, p)) = copies.iter().find(|(r, _)| r == root)
            && exists(Path::new(p))
        {
            return Ok(Some(p.clone()));
        }
        if exists(Path::new(&primary)) {
            return Ok(Some(primary));
        }
        Ok(copies
            .into_iter()
            .map(|(_, p)| p)
            .find(|p| exists(Path::new(p))))
    }

    /// Resolve a snapshot id from its identity, for recording a copy found on
    /// another target.
    pub fn snapshot_id_by_key(&self, source: &str, name: &str, ts: &str) -> SqlResult<Option<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM snapshots WHERE source = ?1 AND name = ?2 AND ts = ?3")?;
        let mut rows = stmt.query_map(rusqlite::params![source, name, ts], |r| r.get(0))?;
        match rows.next() {
            Some(id) => Ok(Some(id?)),
            None => Ok(None),
        }
    }

    /// How many snapshots have a recorded copy on `target_root`.
    pub fn count_snapshots_on_target(&self, target_root: &str) -> SqlResult<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM snapshot_targets WHERE target_root = ?1",
            [target_root],
            |r| r.get(0),
        )
    }

    /// Snapshot ids recorded under `root`, for retiring a mount path that is no
    /// longer configured.
    pub fn snapshots_under_root(&self, root: &str) -> SqlResult<Vec<i64>> {
        let prefix = format!("{}/%", root.trim_end_matches('/'));
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM snapshots WHERE path LIKE ?1 ORDER BY id")?;
        let rows = stmt.query_map([prefix], |row| row.get(0))?;
        rows.collect()
    }

    /// Snapshot ids containing any file whose path matches `path_glob`.
    ///
    /// This is the scoping query for `btrdasd purge` (`bd DAS-Backup-Manager-rt6`):
    /// "which snapshots contain this file". It is series-scoped for the same
    /// reason `get_files_in_snapshot` is — matching a span by raw id range alone
    /// spans unrelated subvolumes (`bd DAS-Backup-Manager-5uq`), and a purge
    /// wired to that would delete the WRONG snapshots, which is data loss rather
    /// than a wrong answer on screen.
    pub fn snapshots_containing(&self, path_glob: &str) -> SqlResult<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT sn.id
             FROM files f
             JOIN spans sp        ON sp.file_id = f.id
             JOIN snapshots ser   ON ser.id = sp.first_snap
             JOIN snapshots sn    ON sn.name = ser.name AND sn.source = ser.source
                                 AND sn.id >= sp.first_snap AND sn.id <= sp.last_snap
             WHERE f.path GLOB ?1
             ORDER BY sn.id",
        )?;
        let rows = stmt.query_map([path_glob], |row| row.get(0))?;
        rows.collect()
    }

    // -----------------------------------------------------------------
    // Reconciliation (bd DAS-Backup-Manager-cu8)
    // -----------------------------------------------------------------

    /// Remove index rows for `doomed` snapshot ids, repairing spans that merely
    /// *touch* them rather than discarding presence information for snapshots
    /// that survive.
    ///
    /// # Span repair, and why whole-span deletion would be wrong
    ///
    /// A span is `(file_id, first_snap, last_snap)` — an id range covering every
    /// snapshot of one series in which the file was present. Retention deletes the
    /// OLDEST snapshots, which are overwhelmingly the `first_snap` end. Dropping any
    /// span that references a doomed id would therefore delete the file's presence
    /// across the whole surviving range too: prune one 2026-08-02 snapshot and the
    /// file silently disappears from every snapshot up to today.
    ///
    /// So endpoints are moved inward to the nearest surviving snapshot of the same
    /// series, and only spans with no surviving snapshot at all are deleted. Spans
    /// whose doomed ids fall strictly *between* the endpoints need no change — the
    /// id simply ceases to exist and can never be matched again.
    ///
    /// Ordering is load-bearing: survivor-less spans are deleted first (an `UPDATE`
    /// to a `NULL` endpoint would violate `NOT NULL`), endpoints are repaired while
    /// the doomed `snapshots` rows still exist to resolve each span's series, and
    /// only then are the snapshot rows themselves removed. Files left with no spans
    /// are deleted last; the existing `files_ad` trigger keeps `files_fts` in step.
    ///
    /// The whole pass is one transaction — a partial prune would leave spans
    /// pointing at snapshot ids that no longer resolve, which reads as an empty
    /// snapshot rather than an error.
    pub fn prune_snapshots(&self, doomed: &[i64]) -> SqlResult<crate::reconcile::PruneStats> {
        use crate::reconcile::PruneStats;

        if doomed.is_empty() {
            return Ok(PruneStats::default());
        }

        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS doomed_snaps(id INTEGER PRIMARY KEY);
             DELETE FROM doomed_snaps;",
        )?;
        {
            let mut ins = tx.prepare("INSERT OR IGNORE INTO doomed_snaps(id) VALUES (?1)")?;
            for id in doomed {
                ins.execute([id])?;
            }
        }

        // (0) Refuse to prune an index that already violates its own foreign keys.
        //
        // `PRAGMA foreign_keys` is ON (see `Database::open`), so re-inserting a
        // repaired span re-validates it: a row whose `last_snap` was ALREADY
        // dangling is tolerated as legacy data but REJECTED on rewrite, aborting
        // the pass with SQLITE_CONSTRAINT_FOREIGNKEY after minutes of work.
        // Observed live 2026-08-24 against an index carrying 14,984,318 such rows
        // (`bd DAS-Backup-Manager-opd`).
        //
        // The check is deliberately scoped to the spans this pass would actually
        // rewrite rather than the whole table, so a healthy index pays a bounded
        // cost instead of a full 85M-row `PRAGMA foreign_key_check`.
        let dangling: i64 = tx.query_row(
            "SELECT COUNT(*) FROM spans s
             WHERE s.first_snap IN (SELECT id FROM doomed_snaps)
               AND NOT EXISTS (SELECT 1 FROM snapshots n WHERE n.id = s.last_snap)",
            [],
            |r| r.get(0),
        )?;
        if dangling > 0 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
                Some(format!(
                    "index has {dangling} span(s) referencing snapshots that do not exist; \
                     refusing to prune (see bd DAS-Backup-Manager-opd — rebuild the index)"
                )),
            ));
        }

        // (A) Spans with no surviving snapshot in their series/range at all.
        let spans_removed = tx.execute(
            "DELETE FROM spans
             WHERE (first_snap IN (SELECT id FROM doomed_snaps)
                 OR last_snap  IN (SELECT id FROM doomed_snaps))
               AND NOT EXISTS (
                   SELECT 1 FROM snapshots s2, snapshots ser
                   WHERE ser.id = spans.first_snap
                     AND s2.name = ser.name AND s2.source = ser.source
                     AND s2.id >= spans.first_snap AND s2.id <= spans.last_snap
                     AND s2.id NOT IN (SELECT id FROM doomed_snaps))",
            [],
        )?;

        // (B) Pull a doomed first_snap forward to the earliest survivor.
        //
        // This CANNOT be a plain UPDATE. spans is keyed (file_id, first_snap),
        // and moving a start forward can land it on a start another span of the
        // same file already occupies — 7,402,503 overlapping span pairs exist in
        // the production index, e.g. `.Trash-0` holding both (219,221) and
        // (220,220) in one series, where pruning 219 moves the first onto 220.
        // A direct UPDATE aborts the whole pass with SQLITE_CONSTRAINT_PRIMARYKEY
        // (1555); an earlier build did exactly that three minutes into a live run.
        //
        // So repairs are materialized first, then re-inserted grouped by their
        // destination key with ON CONFLICT DO UPDATE. Overlapping spans are
        // redundant by definition — (219,221) already covers (220,220) — so the
        // correct resolution is a merge to the union, which the GROUP BY handles
        // for repaired-vs-repaired and the upsert handles for repaired-vs-existing.
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS span_repair(
                 rid INTEGER PRIMARY KEY, file_id INTEGER, last_snap INTEGER, new_first INTEGER);
             DELETE FROM span_repair;",
        )?;
        tx.execute(
            "INSERT INTO span_repair(rid, file_id, last_snap, new_first)
             SELECT s.rowid, s.file_id, s.last_snap,
                    (SELECT MIN(s2.id) FROM snapshots s2, snapshots ser
                     WHERE ser.id = s.first_snap
                       AND s2.name = ser.name AND s2.source = ser.source
                       AND s2.id >= s.first_snap AND s2.id <= s.last_snap
                       AND s2.id NOT IN (SELECT id FROM doomed_snaps))
             FROM spans s
             WHERE s.first_snap IN (SELECT id FROM doomed_snaps)",
            [],
        )?;
        // Detach EVERY candidate, including any with no survivor. Step (A) should
        // already have removed those — a span with no survivor necessarily has a
        // doomed `last_snap`, which (A) matches — but detaching unconditionally
        // means a hypothetical NULL is simply dropped rather than left behind
        // pointing at a snapshot row that is about to disappear.
        let detached = tx.execute(
            "DELETE FROM spans WHERE rowid IN (SELECT rid FROM span_repair)",
            [],
        )?;
        // Accounting has to be derived, not read off the upsert: `INSERT ... ON
        // CONFLICT DO UPDATE` reports ONE change whether it inserted a fresh span
        // or absorbed an existing one, so it cannot distinguish "endpoint moved"
        // from "two spans became one".
        //
        //   groups   — distinct destinations, i.e. spans that survive the repair
        //   collapsed— candidates that merged into each other  (detached - groups)
        //   collided — destinations already occupied by a span that stays put
        let groups: i64 = tx.query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT file_id, new_first
                                   FROM span_repair WHERE new_first IS NOT NULL)",
            [],
            |r| r.get(0),
        )?;
        let collided: i64 = tx.query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT file_id, new_first
                                   FROM span_repair WHERE new_first IS NOT NULL) r
             WHERE EXISTS (SELECT 1 FROM spans s
                           WHERE s.file_id = r.file_id AND s.first_snap = r.new_first)",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO spans(file_id, first_snap, last_snap)
             SELECT file_id, new_first, MAX(last_snap)
             FROM span_repair WHERE new_first IS NOT NULL
             GROUP BY file_id, new_first
             ON CONFLICT(file_id, first_snap)
               DO UPDATE SET last_snap = MAX(last_snap, excluded.last_snap)",
            [],
        )?;
        let groups = groups as usize;
        let collided = collided as usize;
        let repaired_first = groups;
        let merged_away = detached.saturating_sub(groups) + collided;

        // (C) Pull a doomed last_snap back to the latest survivor.
        let repaired_last = tx.execute(
            "UPDATE spans SET last_snap = (
                 SELECT MAX(s2.id) FROM snapshots s2, snapshots ser
                 WHERE ser.id = spans.last_snap
                   AND s2.name = ser.name AND s2.source = ser.source
                   AND s2.id >= spans.first_snap AND s2.id <= spans.last_snap
                   AND s2.id NOT IN (SELECT id FROM doomed_snaps))
             WHERE last_snap IN (SELECT id FROM doomed_snaps)",
            [],
        )?;

        // (D) The snapshot rows themselves.
        let snapshots_removed = tx.execute(
            "DELETE FROM snapshots WHERE id IN (SELECT id FROM doomed_snaps)",
            [],
        )?;

        // (E) Files that no span references any more. files_ad maintains files_fts.
        let files_removed = tx.execute(
            "DELETE FROM files
             WHERE NOT EXISTS (SELECT 1 FROM spans WHERE spans.file_id = files.id)",
            [],
        )?;

        tx.execute_batch("DROP TABLE IF EXISTS doomed_snaps; DROP TABLE IF EXISTS span_repair;")?;
        tx.commit()?;

        Ok(PruneStats {
            snapshots_removed,
            spans_removed: spans_removed + merged_away,
            spans_repaired: repaired_first + repaired_last,
            files_removed,
            snapshots_renamed: 0,
        })
    }

    // -----------------------------------------------------------------
    // Backup run history
    // -----------------------------------------------------------------

    /// Record a completed backup run. Returns the new row ID. A count of
    /// `None` is stored as NULL: the run could not count it.
    pub fn insert_backup_run(&self, run: &NewBackupRun<'_>) -> Result<i64, rusqlite::Error> {
        let errors_str = run.errors.join("\n");
        self.conn.execute(
            "INSERT INTO backup_runs (timestamp, success, mode, snaps_created, snaps_sent, bytes_sent, duration_secs, errors)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                run.timestamp,
                run.success as i32,
                run.mode,
                count_to_sql(run.snaps_created)?,
                count_to_sql(run.snaps_sent)?,
                count_to_sql(run.bytes_sent)?,
                run.duration_secs as i64,
                errors_str,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Get the most recent backup runs, ordered newest first.
    pub fn get_backup_history(
        &self,
        limit: usize,
    ) -> Result<Vec<BackupRunRecord>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, timestamp, success, mode, snaps_created, snaps_sent, bytes_sent, duration_secs, errors
             FROM backup_runs ORDER BY timestamp DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |row| {
            let errors_str: String = row.get(8)?;
            let errors: Vec<String> = if errors_str.is_empty() {
                Vec::new()
            } else {
                errors_str.split('\n').map(|s| s.to_string()).collect()
            };
            Ok(BackupRunRecord {
                id: row.get(0)?,
                timestamp: row.get(1)?,
                success: row.get::<_, i32>(2)? != 0,
                mode: row.get(3)?,
                snaps_created: count_from_sql(row, 4)?,
                snaps_sent: count_from_sql(row, 5)?,
                bytes_sent: count_from_sql(row, 6)?,
                duration_secs: row.get::<_, i64>(7)? as u64,
                errors,
            })
        })?;
        rows.collect()
    }

    // -----------------------------------------------------------------
    // Target usage tracking
    // -----------------------------------------------------------------

    /// Record a target disk usage snapshot.
    pub fn insert_target_usage(
        &self,
        timestamp: i64,
        target_label: &str,
        total_bytes: u64,
        used_bytes: u64,
        snapshot_count: usize,
    ) -> SqlResult<i64> {
        self.conn.execute(
            "INSERT INTO target_usage (timestamp, target_label, total_bytes, used_bytes, snapshot_count)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                timestamp,
                target_label,
                total_bytes as i64,
                used_bytes as i64,
                snapshot_count as i64,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Get usage history for a specific target over the last N days.
    pub fn get_target_usage_history(
        &self,
        target_label: &str,
        days: u32,
    ) -> SqlResult<Vec<TargetUsageRecord>> {
        let cutoff = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before UNIX epoch")
            .as_secs() as i64
            - (days as i64 * 86400);
        let mut stmt = self.conn.prepare(
            "SELECT id, timestamp, target_label, total_bytes, used_bytes, snapshot_count
             FROM target_usage
             WHERE target_label = ?1 AND timestamp >= ?2
             ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![target_label, cutoff], |row| {
            Ok(TargetUsageRecord {
                id: row.get(0)?,
                timestamp: row.get(1)?,
                target_label: row.get(2)?,
                total_bytes: row.get::<_, i64>(3)? as u64,
                used_bytes: row.get::<_, i64>(4)? as u64,
                snapshot_count: row.get::<_, i64>(5)? as usize,
            })
        })?;
        rows.collect()
    }
}

/// Input for recording a new backup run.
pub struct NewBackupRun<'a> {
    pub timestamp: i64,
    pub success: bool,
    pub mode: &'a str,
    /// `None`: the run could not count them — stored as NULL, never as 0.
    pub snaps_created: Option<u64>,
    /// `None`: the run could not count them — stored as NULL, never as 0.
    pub snaps_sent: Option<u64>,
    /// `None`: the run could not measure it — stored as NULL, never as 0.
    pub bytes_sent: Option<u64>,
    pub duration_secs: u64,
    pub errors: &'a [String],
}

/// A backup run record from the database.
#[derive(Debug, Clone)]
pub struct BackupRunRecord {
    pub id: i64,
    pub timestamp: i64,
    pub success: bool,
    pub mode: String,
    /// `None`: the run could not count them (NULL in the database).
    pub snaps_created: Option<u64>,
    /// `None`: the run could not count them (NULL in the database).
    pub snaps_sent: Option<u64>,
    /// `None`: the run could not measure it (NULL in the database).
    pub bytes_sent: Option<u64>,
    pub duration_secs: u64,
    pub errors: Vec<String>,
}

/// A run count as stored: NULL when it is not known. A count beyond what
/// SQLite's 64-bit signed integer holds is refused, never wrapped negative.
fn count_to_sql(count: Option<u64>) -> Result<Option<i64>, rusqlite::Error> {
    count
        .map(i64::try_from)
        .transpose()
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// A run count as read: NULL is "not known". A negative value cannot be
/// stored (the column's CHECK), so one read back is an error, not a count.
fn count_from_sql(row: &rusqlite::Row<'_>, idx: usize) -> Result<Option<u64>, rusqlite::Error> {
    row.get::<_, Option<i64>>(idx)?
        .map(|n| u64::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(idx, n)))
        .transpose()
}

/// Why the schema-4 migration declined to rebuild `backup_runs`.
fn migration_refused(why: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some(format!("cannot migrate backup_runs to schema 4: {why}")),
    )
}

/// A target usage record from the database.
#[derive(Debug, Clone)]
pub struct TargetUsageRecord {
    pub id: i64,
    pub timestamp: i64,
    pub target_label: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub snapshot_count: usize,
}

// ---------------------------------------------------------------------------
// Subvolume coverage (schema 5, bd DAS-Backup-Manager-sp78.1)
// ---------------------------------------------------------------------------

/// One `(volume, subvolume, target)` pair in the coverage baseline: covered
/// (`dropped_since` is `None`), or dropped and not yet restored, gone from
/// disk or accepted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CoverageRow {
    pub volume: String,
    /// `.` is the volume's top level.
    pub subvolume: String,
    /// The target's label.
    pub target: String,
    /// The target's `mount_uuid`, else its first serial: how a renamed target
    /// is recognised. `None` when it has neither.
    pub target_identity: Option<String>,
    /// For the report's wording and for recognising a re-adoption; never part
    /// of the key.
    pub source_label: String,
    pub first_covered: String,
    /// The last date the configuration scheduled the pair.
    pub last_covered: String,
    pub dropped_since: Option<String>,
    /// How many recorded checks have found it dropped.
    pub dropped_checks: u32,
    /// The latest "why" for a dropped pair.
    pub drop_rule: Option<String>,
    /// The subvolume's own btrfs UUID, as the last read listing gave it, so a
    /// rename is followed and not read as one gone and one new (bd
    /// DAS-Backup-Manager-sp78.5). `None` for a row recorded before that, a
    /// top level (which has none) or a listing that gave none: such a row
    /// is paired by path alone.
    pub subvol_uuid: Option<String>,
    /// The source volume's filesystem UUID, as the last read listing gave it
    /// (`findmnt`, checked against the configured device), so a mount path
    /// moved on the same filesystem is followed (bd
    /// DAS-Backup-Manager-sp78.6). `None` for a row recorded before that or
    /// from a volume that was not read: such a row is paired by path alone.
    pub volume_uuid: Option<String>,
}

/// The one-row summary of the recorded checks.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CoverageState {
    pub first_recorded: String,
    pub last_recorded: String,
    pub checks: u32,
}

/// What the last recorded check left: its summary and every pair it kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub state: CoverageState,
    pub rows: Vec<CoverageRow>,
}

/// One pair an operator accepted as no longer backed up, kept as the audit
/// log `subvol coverage list` prints.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AcceptedCoverage {
    pub volume: String,
    pub subvolume: String,
    pub target: String,
    pub drop_rule: String,
    pub dropped_since: String,
    pub accepted_at: String,
}

/// Whether `name` is a table in `conn`'s database.
fn table_exists(conn: &Connection, name: &str) -> SqlResult<bool> {
    conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .exists([name])
}

/// A stored count as a `u32`: anything else is an error, never a count.
fn u32_from_sql(row: &rusqlite::Row<'_>, idx: usize) -> SqlResult<u32> {
    let n: i64 = row.get(idx)?;
    u32::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(idx, n))
}

/// The baseline in `conn`, or `None` when there is none yet: a database older
/// than schema 5 (no `coverage_state` table), or no recorded check.
fn read_baseline(conn: &Connection) -> SqlResult<Option<Baseline>> {
    if !table_exists(conn, "coverage_state")? {
        return Ok(None);
    }
    let state = conn
        .query_row(
            "SELECT first_recorded, last_recorded, checks FROM coverage_state WHERE id = 1",
            [],
            |r| {
                Ok(CoverageState {
                    first_recorded: r.get(0)?,
                    last_recorded: r.get(1)?,
                    checks: u32_from_sql(r, 2)?,
                })
            },
        )
        .optional()?;
    let Some(state) = state else {
        return Ok(None);
    };
    // A schema-5/6 table read read-only is never migrated: it has no UUID
    // column, and every row then reads "not known".
    let column_or_null = |name: &'static str| -> SqlResult<&'static str> {
        Ok(
            if conn
                .prepare("SELECT 1 FROM pragma_table_info('coverage_baseline') WHERE name = ?1")?
                .exists([name])?
            {
                name
            } else {
                "NULL"
            },
        )
    };
    let uuid_column = column_or_null("subvol_uuid")?;
    let volume_uuid_column = column_or_null("volume_uuid")?;
    let rows = conn
        .prepare(&format!(
            "SELECT volume, subvolume, target, target_identity, source_label, first_covered,
                    last_covered, dropped_since, dropped_checks, drop_rule, {uuid_column},
                    {volume_uuid_column}
             FROM coverage_baseline ORDER BY volume, subvolume, target"
        ))?
        .query_map([], |r| {
            Ok(CoverageRow {
                volume: r.get(0)?,
                subvolume: r.get(1)?,
                target: r.get(2)?,
                target_identity: r.get(3)?,
                source_label: r.get(4)?,
                first_covered: r.get(5)?,
                last_covered: r.get(6)?,
                dropped_since: r.get(7)?,
                dropped_checks: u32_from_sql(r, 8)?,
                drop_rule: r.get(9)?,
                subvol_uuid: r.get(10)?,
                volume_uuid: r.get(11)?,
            })
        })?
        .collect::<SqlResult<_>>()?;
    Ok(Some(Baseline { state, rows }))
}

/// Every accepted pair, oldest first; none in a database older than schema 5.
fn read_accepted(conn: &Connection) -> SqlResult<Vec<AcceptedCoverage>> {
    if !table_exists(conn, "coverage_accepted")? {
        return Ok(Vec::new());
    }
    conn.prepare(
        "SELECT volume, subvolume, target, drop_rule, dropped_since, accepted_at
         FROM coverage_accepted ORDER BY id",
    )?
    .query_map([], |r| {
        Ok(AcceptedCoverage {
            volume: r.get(0)?,
            subvolume: r.get(1)?,
            target: r.get(2)?,
            drop_rule: r.get(3)?,
            dropped_since: r.get(4)?,
            accepted_at: r.get(5)?,
        })
    })?
    .collect()
}

/// `path` opened read-only — never created, never migrated, never written —
/// or `None` when no file is there. Any other failure is an error.
pub fn open_read_only(path: &Path) -> Result<Option<Connection>, String> {
    let what = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    if !path.try_exists().map_err(|e| what(&e))? {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| what(&e))?;
    conn.busy_timeout(Duration::from_secs(30))
        .map_err(|e| what(&e))?;
    Ok(Some(conn))
}

/// The timestamp (Unix seconds) of the newest recorded backup run at `path`,
/// read as [`open_read_only`] reads: `None` when no file is there or no run
/// is recorded; `Err` when it cannot be opened or read — never `None` for a
/// database that could not be asked (bd DAS-Backup-Manager-12k).
pub fn newest_backup_run_read_only(path: &Path) -> Result<Option<i64>, String> {
    match open_read_only(path)? {
        None => Ok(None),
        Some(conn) => conn
            .query_row("SELECT MAX(timestamp) FROM backup_runs", [], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// The time (Unix seconds) the newest SUCCESSFUL backup run ended, read as
/// [`newest_backup_run_read_only`] reads: a failed run is not a backup.
pub fn newest_successful_run_read_only(path: &Path) -> Result<Option<i64>, String> {
    match open_read_only(path)? {
        None => Ok(None),
        Some(conn) => conn
            .query_row(
                "SELECT MAX(timestamp) FROM backup_runs WHERE success != 0",
                [],
                |r| r.get::<_, Option<i64>>(0),
            )
            .map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// How many backup runs the history at `path` records with a timestamp in
/// `[from, to]` (Unix seconds), read as [`open_read_only`] reads: `None` when
/// no database is there; `Err` when it cannot be read — never 0 for a
/// database that could not be asked (bd DAS-Backup-Manager-su1b.11).
pub fn count_backup_runs_between_read_only(
    path: &Path,
    from: i64,
    to: i64,
) -> Result<Option<u64>, String> {
    match open_read_only(path)? {
        None => Ok(None),
        Some(conn) => conn
            .query_row(
                "SELECT COUNT(*) FROM backup_runs WHERE timestamp >= ?1 AND timestamp <= ?2",
                [from, to],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| Some(n.max(0) as u64))
            .map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// One `btrdasd raid accept`, for the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaidAcceptance {
    pub accepted_at: i64,
    pub target: String,
    pub fsid: String,
    /// `<devid> <dev_uuid>` of each member accepted, comma-separated.
    pub accepted: String,
    /// `<devid> <dev_uuid>` of each member given up, comma-separated.
    pub rejected: String,
    pub period_since: i64,
    pub period_last: i64,
}

/// The coverage baseline at `path`, read without creating or migrating
/// anything: `None` when the file is absent, older than schema 5, or holds
/// no recorded check; `Err` when it cannot be opened or read.
pub fn read_coverage_read_only(path: &Path) -> Result<Option<Baseline>, String> {
    match open_read_only(path)? {
        None => Ok(None),
        Some(conn) => read_baseline(&conn).map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// The accept log at `path`, read as [`read_coverage_read_only`] reads.
pub fn read_accepted_read_only(path: &Path) -> Result<Vec<AcceptedCoverage>, String> {
    match open_read_only(path)? {
        None => Ok(Vec::new()),
        Some(conn) => read_accepted(&conn).map_err(|e| format!("{}: {e}", path.display())),
    }
}

impl Database {
    /// Record one `btrdasd raid accept` (bd DAS-Backup-Manager-su1b.11).
    pub fn record_raid_accept(&self, a: &RaidAcceptance) -> SqlResult<i64> {
        self.conn.execute(
            "INSERT INTO raid_accepted
                 (accepted_at, target, fsid, accepted, rejected, period_since, period_last)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                a.accepted_at,
                a.target,
                a.fsid,
                a.accepted,
                a.rejected,
                a.period_since,
                a.period_last
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Every recorded `raid accept`, oldest first.
    pub fn raid_acceptances(&self) -> SqlResult<Vec<RaidAcceptance>> {
        self.conn
            .prepare(
                "SELECT accepted_at, target, fsid, accepted, rejected, period_since, period_last
                 FROM raid_accepted ORDER BY id",
            )?
            .query_map([], |r| {
                Ok(RaidAcceptance {
                    accepted_at: r.get(0)?,
                    target: r.get(1)?,
                    fsid: r.get(2)?,
                    accepted: r.get(3)?,
                    rejected: r.get(4)?,
                    period_since: r.get(5)?,
                    period_last: r.get(6)?,
                })
            })?
            .collect()
    }

    /// The coverage baseline, as [`read_coverage_read_only`] defines it.
    pub fn coverage_baseline(&self) -> SqlResult<Option<Baseline>> {
        read_baseline(&self.conn)
    }

    /// Every accepted pair, oldest first.
    pub fn coverage_accepted(&self) -> SqlResult<Vec<AcceptedCoverage>> {
        read_accepted(&self.conn)
    }

    /// Compare and record in one IMMEDIATE transaction: read the baseline,
    /// hand it to `f` (pure), and replace the baseline and the state with
    /// what `f` returns. Returns `f`'s outcome only once the write is
    /// committed; on any error nothing is changed and the error is returned.
    pub fn record_coverage<T, F>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce(Option<Baseline>) -> (T, Vec<CoverageRow>, CoverageState),
    {
        let write = || -> SqlResult<T> {
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let (outcome, rows, state) = f(read_baseline(&tx)?);
            tx.execute("DELETE FROM coverage_baseline", [])?;
            {
                let mut insert = tx.prepare(
                    "INSERT INTO coverage_baseline (volume, subvolume, target, target_identity,
                         source_label, first_covered, last_covered, dropped_since,
                         dropped_checks, drop_rule, subvol_uuid, volume_uuid)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?;
                for r in &rows {
                    insert.execute(rusqlite::params![
                        r.volume,
                        r.subvolume,
                        r.target,
                        r.target_identity,
                        r.source_label,
                        r.first_covered,
                        r.last_covered,
                        r.dropped_since,
                        i64::from(r.dropped_checks),
                        r.drop_rule,
                        r.subvol_uuid,
                        r.volume_uuid
                    ])?;
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO coverage_state (id, first_recorded, last_recorded, checks)
                 VALUES (1, ?1, ?2, ?3)",
                rusqlite::params![
                    state.first_recorded,
                    state.last_recorded,
                    i64::from(state.checks)
                ],
            )?;
            tx.commit()?;
            Ok(outcome)
        };
        write().map_err(|e| e.to_string())
    }

    /// Accept the dropped pairs that match every filter given (`None` matches
    /// anything): each goes into the accept log and leaves the baseline, in
    /// one IMMEDIATE transaction. A covered pair is never accepted. Returns
    /// what was accepted; nothing matching is `Ok` of an empty list, with
    /// nothing changed.
    pub fn accept_coverage(
        &self,
        volume: Option<&str>,
        subvolume: Option<&str>,
        target: Option<&str>,
        accepted_at: &str,
    ) -> Result<Vec<AcceptedCoverage>, String> {
        let accept = || -> SqlResult<Vec<AcceptedCoverage>> {
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let chosen: Vec<AcceptedCoverage> = tx
                .prepare(
                    "SELECT volume, subvolume, target, drop_rule, dropped_since
                     FROM coverage_baseline
                     WHERE dropped_since IS NOT NULL
                       AND (?1 IS NULL OR volume = ?1)
                       AND (?2 IS NULL OR subvolume = ?2)
                       AND (?3 IS NULL OR target = ?3)
                     ORDER BY volume, subvolume, target",
                )?
                .query_map(rusqlite::params![volume, subvolume, target], |r| {
                    Ok(AcceptedCoverage {
                        volume: r.get(0)?,
                        subvolume: r.get(1)?,
                        target: r.get(2)?,
                        drop_rule: r.get(3)?,
                        dropped_since: r.get(4)?,
                        accepted_at: accepted_at.to_string(),
                    })
                })?
                .collect::<SqlResult<_>>()?;
            for a in &chosen {
                tx.execute(
                    "INSERT INTO coverage_accepted (volume, subvolume, target, drop_rule,
                         dropped_since, accepted_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        a.volume,
                        a.subvolume,
                        a.target,
                        a.drop_rule,
                        a.dropped_since,
                        a.accepted_at
                    ],
                )?;
                tx.execute(
                    "DELETE FROM coverage_baseline
                     WHERE volume = ?1 AND subvolume = ?2 AND target = ?3",
                    rusqlite::params![a.volume, a.subvolume, a.target],
                )?;
            }
            tx.commit()?;
            Ok(chosen)
        };
        accept().map_err(|e| e.to_string())
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = self.conn.execute_batch("PRAGMA optimize;");
    }
}

/// Make the index at `path` its owner's alone (0600), creating it so when
/// it is missing: it holds the path of every file in every backup (bd
/// DAS-Backup-Manager-pxl). SQLite gives its `-wal` and `-shm` files the
/// database's mode when it makes them; ones an older version left are
/// narrowed too. An `:memory:` or empty path is left to SQLite.
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Ok(());
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let mut paths = vec![path.to_path_buf()];
    for suffix in ["-wal", "-shm"] {
        let mut p = path.as_os_str().to_os_string();
        p.push(suffix);
        paths.push(p.into());
    }
    for p in paths {
        match std::fs::metadata(&p) {
            Ok(m) if m.is_file() && m.permissions().mode() & 0o077 != 0 => {
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    /// bd DAS-Backup-Manager-su1b.11: the accept log, and the run count an
    /// accept shows, which is unknown rather than 0 when it cannot be read.
    #[test]
    fn raid_accepts_are_logged_and_runs_in_a_period_are_counted() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("i.db");
        assert_eq!(
            count_backup_runs_between_read_only(&path, 0, 10),
            Ok(None),
            "no database"
        );
        let db = Database::open(path.to_str().unwrap()).unwrap();
        for ts in [100, 200, 300, 400] {
            db.conn
                .execute(
                    "INSERT INTO backup_runs (timestamp, success, mode) VALUES (?1, 1, 'incremental')",
                    [ts],
                )
                .unwrap();
        }
        assert_eq!(
            count_backup_runs_between_read_only(&path, 200, 300),
            Ok(Some(2))
        );
        assert_eq!(
            count_backup_runs_between_read_only(&path, 500, 600),
            Ok(Some(0))
        );
        let a = RaidAcceptance {
            accepted_at: 999,
            target: "primary".into(),
            fsid: "5eed0016-0000-4000-8000-000000000016".into(),
            accepted: "2 5eed00a2-0000-4000-8000-0000000000a2".into(),
            rejected: "1 5eed00a1-0000-4000-8000-0000000000a1".into(),
            period_since: 200,
            period_last: 300,
        };
        let id = db.record_raid_accept(&a).unwrap();
        assert!(id > 0);
        assert_eq!(db.raid_acceptances().unwrap(), [a]);
        std::fs::write(dir.path().join("bad.db"), "not sqlite").unwrap();
        assert!(count_backup_runs_between_read_only(&dir.path().join("bad.db"), 0, 1).is_err());
    }
    use super::*;

    /// bd DAS-Backup-Manager-sp78.19: what `owner_only` leaves alone, and
    /// what it does not swallow.
    #[test]
    fn owner_only_skips_sqlite_s_own_names_and_touches_only_regular_files() {
        use std::os::unix::fs::PermissionsExt;
        // An empty path is SQLite's temporary database: nothing to open.
        assert!(owner_only(Path::new("")).is_ok());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        // A directory where the WAL would be is not the WAL: not narrowed.
        let wal = dir.path().join("index.db-wal");
        std::fs::create_dir(&wal).unwrap();
        std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o755)).unwrap();
        owner_only(&path).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&wal), 0o755, "a directory is never chmodded");
        // A sibling that cannot even be looked up is an error, not a pass:
        // a 252-byte name fits, its 256-byte `-wal` does not.
        let long = dir.path().join("d".repeat(252));
        let err = owner_only(&long).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG), "{err}");
    }

    /// bd DAS-Backup-Manager-pxl: the index holds the path of every file in
    /// every backup, so it is the owner's alone — 0600, as is its WAL — and
    /// an index left world-readable by an older version is narrowed on open.
    #[test]
    fn the_index_is_readable_by_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        {
            let db = Database::open(&path).unwrap();
            assert_eq!(mode(&path), 0o600, "a new index");
            db.conn
                .execute_batch("CREATE TABLE IF NOT EXISTS t(x); INSERT INTO t VALUES (1);")
                .unwrap();
            let wal = dir.path().join("index.db-wal");
            assert!(wal.exists());
            assert_eq!(mode(&wal), 0o600, "its WAL");
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        Database::open(&path).unwrap();
        assert_eq!(mode(&path), 0o600, "an existing 0644 index is narrowed");
    }

    /// The two series produced by `interleaved_fixture`.
    const SERIES_A: &str = "projA\u{1f}projects";
    const SERIES_B: &str = "abooks\u{1f}audiobooks";

    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-5uq — span reads must be scoped to one series
    // -----------------------------------------------------------------

    /// Two series whose snapshot ids interleave, exactly as production allocates
    /// them: every source is snapshotted in the same run, so ids alternate.
    fn interleaved_fixture() -> (Database, i64, i64, i64, i64) {
        let db = Database::open(":memory:").unwrap();
        let a1 = db
            .insert_snapshot(
                "projA",
                "20260101T0300",
                "projects",
                "/mnt/t/projects/projA.20260101T0300",
            )
            .unwrap();
        let b1 = db
            .insert_snapshot(
                "abooks",
                "20260101T0300",
                "audiobooks",
                "/mnt/t/audiobooks/abooks.20260101T0300",
            )
            .unwrap();
        let a2 = db
            .insert_snapshot(
                "projA",
                "20260102T0300",
                "projects",
                "/mnt/t/projects/projA.20260102T0300",
            )
            .unwrap();
        let b2 = db
            .insert_snapshot(
                "abooks",
                "20260102T0300",
                "audiobooks",
                "/mnt/t/audiobooks/abooks.20260102T0300",
            )
            .unwrap();
        assert!(a1 < b1 && b1 < a2 && a2 < b2, "fixture must interleave ids");
        (db, a1, b1, a2, b2)
    }

    #[test]
    fn files_in_snapshot_are_scoped_to_their_series() {
        // REGRESSION (5uq): before the fix this returned the projects file too,
        // because span (a1..a2) brackets b1 in raw id space. Live symptom was a
        // cloudflare-manager snapshot listing Stephen King audiobooks.
        let (db, a1, b1, a2, _b2) = interleaved_fixture();

        let proj = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(proj, a1, a2).unwrap();

        let abook = db
            .upsert_file(SERIES_B, "Library/book.opus", "book.opus", 20, 0, 0)
            .unwrap();
        db.insert_span(abook, b1, b1).unwrap();

        let listed = db.get_files_in_snapshot(b1).unwrap();
        let paths: Vec<&str> = listed.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["Library/book.opus"]);
        assert!(
            !paths.contains(&"src/main.rs"),
            "a projects-series span must never appear in an audiobooks snapshot"
        );
    }

    #[test]
    fn count_in_snapshot_is_scoped_to_its_series() {
        let (db, a1, b1, a2, _b2) = interleaved_fixture();
        let proj = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(proj, a1, a2).unwrap();
        // Pre-fix this counted 1 (the foreign projects file); correct answer is 0.
        assert_eq!(db.count_files_in_snapshot(b1).unwrap(), 0);
        assert_eq!(db.count_files_in_snapshot(a1).unwrap(), 1);
    }

    #[test]
    fn paged_listing_is_scoped_to_its_series() {
        let (db, a1, b1, a2, _b2) = interleaved_fixture();
        let proj = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(proj, a1, a2).unwrap();
        assert!(
            db.get_files_in_snapshot_paged(b1, 100, 0)
                .unwrap()
                .is_empty()
        );
        assert_eq!(db.get_files_in_snapshot_paged(a1, 100, 0).unwrap().len(), 1);
    }

    #[test]
    fn same_relative_path_in_two_series_gets_its_own_row() {
        // bd DAS-Backup-Manager-lc9: `path` is relative to the snapshot root, so
        // the same string occurs in many subvolumes. Keyed on `path` alone these
        // collapsed into ONE row and clobbered each other's size/mtime. Keyed on
        // (series, path) each series keeps its own metadata.
        let (db, a1, b1, a2, b2) = interleaved_fixture();
        let proj = db
            .upsert_file(SERIES_A, "packaging/PKGBUILD", "PKGBUILD", 111, 1, 0)
            .unwrap();
        let abook = db
            .upsert_file(SERIES_B, "packaging/PKGBUILD", "PKGBUILD", 222, 2, 0)
            .unwrap();
        assert_ne!(proj, abook, "same path in two series must not share a row");

        db.insert_span(proj, a1, a2).unwrap();
        db.insert_span(abook, b1, b2).unwrap();

        // Each series reports its OWN size, not whichever was written last.
        let pa = db
            .get_file(SERIES_A, "packaging/PKGBUILD")
            .unwrap()
            .unwrap();
        let pb = db
            .get_file(SERIES_B, "packaging/PKGBUILD")
            .unwrap()
            .unwrap();
        assert_eq!((pa.size, pb.size), (111, 222));
        assert_eq!(db.get_files_in_snapshot(a1).unwrap().len(), 1);
        assert_eq!(db.get_files_in_snapshot(b1).unwrap().len(), 1);
    }

    #[test]
    fn upsert_is_scoped_to_its_series() {
        // Writing the same path under a different series must INSERT, not UPDATE.
        let db = Database::open(":memory:").unwrap();
        let a = db
            .upsert_file(SERIES_A, "x.txt", "x.txt", 10, 0, 0)
            .unwrap();
        let b = db
            .upsert_file(SERIES_B, "x.txt", "x.txt", 20, 0, 0)
            .unwrap();
        assert_ne!(a, b);
        assert_eq!(db.get_file(SERIES_A, "x.txt").unwrap().unwrap().size, 10);
        assert_eq!(db.get_file(SERIES_B, "x.txt").unwrap().unwrap().size, 20);
    }

    #[test]
    fn rebuild_clears_content_but_keeps_history() {
        let db = Database::open(":memory:").unwrap();
        let sid = db
            .insert_snapshot("s", "T1", "src", "/mnt/t/src/s.T1")
            .unwrap();
        let f = db.upsert_file(SERIES_A, "x.txt", "x.txt", 1, 0, 0).unwrap();
        db.insert_span(f, sid, sid).unwrap();
        db.insert_backup_run(&NewBackupRun {
            timestamp: 1,
            success: true,
            mode: "incremental",
            snaps_created: Some(1),
            snaps_sent: Some(1),
            bytes_sent: Some(1),
            duration_secs: 1,
            errors: &[],
        })
        .unwrap();

        db.rebuild_content_tables().unwrap();

        // Content gone...
        assert_eq!(db.list_snapshots().unwrap().len(), 0);
        assert!(db.get_file(SERIES_A, "x.txt").unwrap().is_none());
        assert!(db.search("x.txt", 10).unwrap().is_empty());
        let spans: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM spans", [], |r| r.get(0))
            .unwrap();
        assert_eq!(spans, 0);

        // ...history kept, and the schema is usable again.
        assert_eq!(db.get_backup_history(10).unwrap().len(), 1);
        let sid2 = db
            .insert_snapshot("s", "T2", "src", "/mnt/t/src/s.T2")
            .unwrap();
        let f2 = db.upsert_file(SERIES_A, "y.txt", "y.txt", 2, 0, 0).unwrap();
        db.insert_span(f2, sid2, sid2).unwrap();
        assert_eq!(db.get_files_in_snapshot(sid2).unwrap().len(), 1);
    }

    #[test]
    fn opens_and_migrates_a_v1_database() {
        // REGRESSION: every other test uses :memory:, where CREATE TABLE builds
        // `files` WITH `series`. Only a pre-existing v1 database exercises the
        // migration — and the first attempt failed there with "no such column:
        // series" because SCHEMA_SQL indexed a column migrate() had not added yet.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v1.db");

        // Build a v1-shaped database: files keyed on path alone, no series.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE snapshots (
                     id INTEGER PRIMARY KEY, name TEXT NOT NULL, ts TEXT NOT NULL,
                     source TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
                     indexed_at INTEGER NOT NULL);
                 CREATE TABLE files (
                     id INTEGER PRIMARY KEY, path TEXT NOT NULL, name TEXT NOT NULL,
                     size INTEGER NOT NULL DEFAULT 0, mtime INTEGER NOT NULL DEFAULT 0,
                     type INTEGER NOT NULL DEFAULT 0);
                 CREATE UNIQUE INDEX idx_files_path ON files(path);
                 INSERT INTO files(path, name, size) VALUES ('a.txt', 'a.txt', 7);",
            )
            .unwrap();
        }

        let db = Database::open(&path).expect("must migrate a v1 database, not fail");

        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Column added, old unique index replaced by the series-scoped one.
        assert!(
            db.conn
                .prepare("SELECT 1 FROM pragma_table_info('files') WHERE name='series'")
                .unwrap()
                .exists([])
                .unwrap()
        );
        let idx: Vec<String> = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='files'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(idx.contains(&"idx_files_series_path".to_string()));
        assert!(!idx.contains(&"idx_files_path".to_string()));

        // Legacy rows survive with an empty series, and are still reachable.
        assert_eq!(db.get_file("", "a.txt").unwrap().unwrap().size, 7);

        // Re-opening an already-migrated database is a no-op, not an error.
        drop(db);
        Database::open(&path).expect("second open must succeed");
    }

    #[test]
    fn rebuild_recreates_the_series_index() {
        let db = Database::open(":memory:").unwrap();
        db.rebuild_content_tables().unwrap();
        let idx: Vec<String> = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='files'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            idx.contains(&"idx_files_series_path".to_string()),
            "rebuild must recreate the unique index, got {idx:?}"
        );
    }

    #[test]
    fn cache_size_is_configured_in_kibibytes_not_pages() {
        // The SIGN of cache_size selects the unit: negative is KiB, positive is
        // PAGES. Losing the minus turns a 256 MiB cache into 262144 pages (~1 GiB
        // at 4K) with no error anywhere (bd DAS-Backup-Manager-bxl).
        let db = Database::open(":memory:").unwrap();
        let cache: i64 = db
            .conn
            .pragma_query_value(None, "cache_size", |r| r.get(0))
            .unwrap();
        assert!(
            cache < 0,
            "cache_size must stay negative (KiB); got {cache}, which SQLite reads as pages"
        );
        assert_eq!(cache, -262_144);
    }

    #[test]
    fn usage_history_window_excludes_older_records() {
        // Guards the cutoff arithmetic (now - days*86400). Any other operator
        // moves the boundary and silently returns the wrong window.
        let db = Database::open(":memory:").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let day = 86_400;

        db.insert_target_usage(now - 2 * day, "t", 100, 50, 1)
            .unwrap();
        db.insert_target_usage(now - 12 * 3600, "t", 100, 60, 2)
            .unwrap();

        // A 1-day window sees only the 12-hour-old row.
        let recent = db.get_target_usage_history("t", 1).unwrap();
        assert_eq!(
            recent.len(),
            1,
            "1-day window must exclude the 2-day-old row"
        );

        // A 7-day window sees both.
        assert_eq!(db.get_target_usage_history("t", 7).unwrap().len(), 2);

        // Another label is not included.
        assert!(db.get_target_usage_history("other", 7).unwrap().is_empty());
    }

    #[test]
    fn series_key_joins_name_and_source_unambiguously() {
        // The key must actually contain both halves and the US separator: a
        // constant or empty return would silently merge every subvolume back
        // into one bucket, undoing lc9 with no test noticing.
        let k = series_key("projA", "projects");
        assert_eq!(k, format!("projA{SERIES_SEP}projects"));
        assert!(k.starts_with("projA"));
        assert!(k.ends_with("projects"));

        // Distinct inputs must not collide — including the case a printable
        // separator would break, where one name ends with the other's prefix.
        assert_ne!(series_key("a", "bc"), series_key("ab", "c"));
        assert_ne!(series_key("x", "y"), series_key("y", "x"));

        // The separator cannot occur in a subvolume name or source label, which
        // is the property that makes the key safe without escaping.
        assert!(!"projA".contains(SERIES_SEP));
        assert!(!"projects".contains(SERIES_SEP));
    }

    #[test]
    fn snapshots_containing_finds_only_the_series_that_holds_the_file() {
        // The purge scoping query. A file in one series must not drag snapshots
        // of another into the plan — that would delete the wrong backups.
        let (db, a1, b1, a2, b2) = interleaved_fixture();
        let secret = db
            .upsert_file(SERIES_A, "config/secret.env", "secret.env", 1, 0, 0)
            .unwrap();
        db.insert_span(secret, a1, a2).unwrap();
        let other = db
            .upsert_file(SERIES_B, "Library/book.opus", "book.opus", 1, 0, 0)
            .unwrap();
        db.insert_span(other, b1, b2).unwrap();

        let hits = db.snapshots_containing("*secret.env").unwrap();
        assert_eq!(hits, vec![a1, a2], "must return only series A's snapshots");

        assert!(
            db.snapshots_containing("*nothing-like-this*")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn deletes_dangling_spans_and_their_orphan_files() {
        // bd DAS-Backup-Manager-opd. Build the production shape: a span whose
        // last_snap names a snapshot that no longer exists.
        let (db, ids) = one_series(3);
        let (a1, a2, a3) = (ids[0], ids[1], ids[2]);
        let doomed = db
            .upsert_file(SERIES_A, "gone.txt", "gone.txt", 1, 0, 0)
            .unwrap();
        db.insert_span(doomed, a1, a3).unwrap();
        let kept = db
            .upsert_file(SERIES_A, "kept.txt", "kept.txt", 1, 0, 0)
            .unwrap();
        db.insert_span(kept, a1, a2).unwrap();

        // Only a non-enforcing connection could have created this state, which is
        // exactly how production acquired it.
        db.conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        db.conn
            .execute("DELETE FROM snapshots WHERE id = ?1", [a3])
            .unwrap();
        db.conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        assert!(
            db.prune_snapshots(&[a1]).is_err(),
            "guard should still refuse"
        );

        let (spans, files) = db.delete_dangling_spans().unwrap();
        assert_eq!(spans, 1);
        assert_eq!(files, 1, "the file left with no spans goes too");

        // The healthy span and its file are untouched...
        assert!(db.get_file(SERIES_A, "kept.txt").unwrap().is_some());
        assert_eq!(db.get_files_in_snapshot(a2).unwrap().len(), 1);
        assert!(db.get_file(SERIES_A, "gone.txt").unwrap().is_none());
        // ...and search stops serving the removed one.
        assert!(db.search("gone.txt", 10).unwrap().is_empty());

        // ...and the prune that was blocked now runs.
        assert!(
            db.prune_snapshots(&[a1]).is_ok(),
            "repair must unblock the prune"
        );
    }

    #[test]
    fn repairing_a_clean_index_changes_nothing() {
        let (db, ids) = one_series(2);
        let f = db.upsert_file(SERIES_A, "x.txt", "x.txt", 1, 0, 0).unwrap();
        db.insert_span(f, ids[0], ids[1]).unwrap();
        assert_eq!(db.delete_dangling_spans().unwrap(), (0, 0));
        assert_eq!(db.get_files_in_snapshot(ids[1]).unwrap().len(), 1);
    }

    #[test]
    fn snapshots_under_root_matches_on_a_path_boundary() {
        // bd DAS-Backup-Manager-wl8. The prefix must not let `/mnt/backup-22`
        // capture rows under `/mnt/backup-22tb` — retiring a root by a sloppy
        // prefix would delete a live target's index rows.
        let db = Database::open(":memory:").unwrap();
        let retired = db
            .insert_snapshot("s", "T1", "nvme", "/mnt/backup-system-mirror/nvme/s.T1")
            .unwrap();
        let live = db
            .insert_snapshot("s", "T2", "nvme", "/mnt/backup-22tb/nvme/s.T2")
            .unwrap();
        let near_miss = db
            .insert_snapshot("s", "T3", "nvme", "/mnt/backup-22/nvme/s.T3")
            .unwrap();

        assert_eq!(
            db.snapshots_under_root("/mnt/backup-system-mirror")
                .unwrap(),
            vec![retired]
        );
        assert_eq!(
            db.snapshots_under_root("/mnt/backup-22").unwrap(),
            vec![near_miss]
        );
        assert_eq!(
            db.snapshots_under_root("/mnt/backup-22tb").unwrap(),
            vec![live]
        );
        // A trailing slash must behave identically.
        assert_eq!(
            db.snapshots_under_root("/mnt/backup-22tb/").unwrap(),
            vec![live]
        );
    }

    #[test]
    fn series_scoped_fetch_matches_the_span_scoped_one_on_v2_data() {
        // The fast path used by the indexer must agree with the read path on data
        // that carries a real series — otherwise a rebuild would silently produce
        // a different index than an incremental walk.
        let (db, a1, b1, a2, _b2) = interleaved_fixture();
        let proj = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(proj, a1, a2).unwrap();
        let abook = db
            .upsert_file(SERIES_B, "Library/book.opus", "book.opus", 20, 0, 0)
            .unwrap();
        db.insert_span(abook, b1, b1).unwrap();

        for (series, id) in [(SERIES_A, a1), (SERIES_A, a2), (SERIES_B, b1)] {
            let fast: Vec<String> = db
                .get_files_in_series_snapshot(series, id)
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect();
            let slow: Vec<String> = db
                .get_files_in_snapshot(id)
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect();
            assert_eq!(fast, slow, "series={series} snap={id}");
        }
    }

    #[test]
    fn series_scoped_fetch_returns_nothing_for_unmigrated_rows() {
        // Rows migrated from v1 carry series='' and cannot be matched by series.
        // Returning nothing is correct — the file is re-indexed under its real
        // series — and this pins that behaviour so it is a decision, not a
        // surprise.
        let (db, a1, _b1, a2, _b2) = interleaved_fixture();
        let legacy = db
            .upsert_file("", "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(legacy, a1, a2).unwrap();

        assert!(
            db.get_files_in_series_snapshot(SERIES_A, a1)
                .unwrap()
                .is_empty()
        );
        // The read path still finds it, which is why it keeps span-derived scoping.
        assert_eq!(db.get_files_in_snapshot(a1).unwrap().len(), 1);
    }

    #[test]
    fn records_and_reads_back_per_target_presence() {
        // bd DAS-Backup-Manager-gt0. One logical snapshot, copies on two targets.
        let db = Database::open(":memory:").unwrap();
        let id = db
            .insert_snapshot(
                "proj",
                "T1",
                "projects",
                "/mnt/backup-22tb/projects/proj.T1",
            )
            .unwrap();
        db.record_snapshot_target(id, "/mnt/backup-22tb", "/mnt/backup-22tb/projects/proj.T1")
            .unwrap();
        db.record_snapshot_target(
            id,
            "/mnt/backup-system-recovery-A",
            "/mnt/backup-system-recovery-A/projects/proj.T1",
        )
        .unwrap();

        let targets = db.targets_for_snapshot(id).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].0, "/mnt/backup-22tb");
        assert_eq!(targets[1].0, "/mnt/backup-system-recovery-A");
        assert_eq!(db.count_snapshots_on_target("/mnt/backup-22tb").unwrap(), 1);
        assert_eq!(
            db.count_snapshots_on_target("/mnt/backup-system-recovery-A")
                .unwrap(),
            1
        );
        assert_eq!(db.count_snapshots_on_target("/mnt/nowhere").unwrap(), 0);
    }

    #[test]
    fn recording_the_same_target_twice_updates_rather_than_fails() {
        // Re-walking a target must be idempotent, not an error.
        let db = Database::open(":memory:").unwrap();
        let id = db
            .insert_snapshot(
                "proj",
                "T1",
                "projects",
                "/mnt/backup-22tb/projects/proj.T1",
            )
            .unwrap();
        db.record_snapshot_target(id, "/mnt/backup-22tb", "/old/path")
            .unwrap();
        db.record_snapshot_target(id, "/mnt/backup-22tb", "/new/path")
            .unwrap();
        let targets = db.targets_for_snapshot(id).unwrap();
        assert_eq!(
            targets,
            vec![("/mnt/backup-22tb".into(), "/new/path".into())]
        );
    }

    #[test]
    fn snapshot_id_resolves_by_identity_not_path() {
        // The same snapshot under a different mount path must resolve to the same
        // row — that identity is exactly why it is indexed once.
        let db = Database::open(":memory:").unwrap();
        let id = db
            .insert_snapshot(
                "proj",
                "T1",
                "projects",
                "/mnt/backup-22tb/projects/proj.T1",
            )
            .unwrap();
        assert_eq!(
            db.snapshot_id_by_key("projects", "proj", "T1").unwrap(),
            Some(id)
        );
        assert_eq!(
            db.snapshot_id_by_key("projects", "proj", "T2").unwrap(),
            None
        );
        assert_eq!(db.snapshot_id_by_key("nvme", "proj", "T1").unwrap(), None);
    }

    #[test]
    fn pruning_a_snapshot_drops_its_target_rows() {
        // Otherwise presence rows outlive the snapshot and reintroduce exactly the
        // stale-row problem cu8 was about.
        let (db, ids) = one_series(2);
        let f = db.upsert_file(SERIES_A, "x.txt", "x.txt", 1, 0, 0).unwrap();
        db.insert_span(f, ids[0], ids[1]).unwrap();
        db.record_snapshot_target(ids[0], "/mnt/backup-22tb", "/mnt/backup-22tb/p/a.T0")
            .unwrap();
        assert_eq!(db.count_snapshots_on_target("/mnt/backup-22tb").unwrap(), 1);

        db.prune_snapshots(&[ids[0]]).unwrap();

        assert_eq!(
            db.count_snapshots_on_target("/mnt/backup-22tb").unwrap(),
            0,
            "presence rows must not outlive their snapshot"
        );
    }

    #[test]
    fn schema_version_is_stamped() {
        let db = Database::open(":memory:").unwrap();
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn unknown_snapshot_id_lists_nothing() {
        let (db, a1, _b1, a2, _b2) = interleaved_fixture();
        let f = db.upsert_file(SERIES_A, "x", "x", 1, 0, 0).unwrap();
        db.insert_span(f, a1, a2).unwrap();
        assert!(db.get_files_in_snapshot(9999).unwrap().is_empty());
    }

    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-cu8 — pruning deleted snapshots
    // -----------------------------------------------------------------

    #[test]
    fn prune_repairs_a_span_whose_first_snap_is_deleted() {
        // The retention-shaped case: the OLDEST snapshot goes. Deleting the whole
        // span would erase the file from every surviving snapshot too.
        let (db, a1, _b1, a2, _b2) = interleaved_fixture();
        let f = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(f, a1, a2).unwrap();

        let stats = db.prune_snapshots(&[a1]).unwrap();
        assert_eq!(stats.snapshots_removed, 1);
        assert_eq!(stats.spans_repaired, 1);
        assert_eq!(stats.spans_removed, 0);
        assert_eq!(stats.files_removed, 0);

        // The file must still be listed in the snapshot that survived.
        let listed = db.get_files_in_snapshot(a2).unwrap();
        assert_eq!(listed.len(), 1, "surviving snapshot lost its file");
        let (first, last): (i64, i64) = db
            .conn
            .query_row("SELECT first_snap, last_snap FROM spans", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((first, last), (a2, a2));
    }

    #[test]
    fn prune_removes_a_span_with_no_survivors_and_its_orphan_file() {
        let (db, a1, _b1, a2, _b2) = interleaved_fixture();
        let f = db
            .upsert_file(SERIES_A, "gone.txt", "gone.txt", 1, 0, 0)
            .unwrap();
        db.insert_span(f, a1, a2).unwrap();

        let stats = db.prune_snapshots(&[a1, a2]).unwrap();
        assert_eq!(stats.snapshots_removed, 2);
        assert_eq!(stats.spans_removed, 1);
        assert_eq!(stats.files_removed, 1);
        assert!(db.get_file(SERIES_A, "gone.txt").unwrap().is_none());
    }

    #[test]
    fn prune_leaves_other_series_untouched() {
        let (db, a1, b1, a2, b2) = interleaved_fixture();
        let proj = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(proj, a1, a2).unwrap();
        let abook = db
            .upsert_file(SERIES_B, "Library/book.opus", "book.opus", 20, 0, 0)
            .unwrap();
        db.insert_span(abook, b1, b2).unwrap();

        db.prune_snapshots(&[a1, a2]).unwrap();

        assert_eq!(db.get_files_in_snapshot(b1).unwrap().len(), 1);
        assert!(
            db.get_file(SERIES_B, "Library/book.opus")
                .unwrap()
                .is_some()
        );
        let remaining: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 2);
    }

    #[test]
    fn prune_repairs_both_ends_of_a_span() {
        // Both endpoints doomed with a survivor between them. Distinguishes
        // `repaired_first + repaired_last` from any other combination of the two —
        // every earlier prune test moves only one end, so `+` vs `-` was invisible.
        let db = Database::open(":memory:").unwrap();
        let a1 = db
            .insert_snapshot("projA", "T1", "projects", "/mnt/t/projects/projA.T1")
            .unwrap();
        let a2 = db
            .insert_snapshot("projA", "T2", "projects", "/mnt/t/projects/projA.T2")
            .unwrap();
        let a3 = db
            .insert_snapshot("projA", "T3", "projects", "/mnt/t/projects/projA.T3")
            .unwrap();
        let f = db
            .upsert_file(SERIES_A, "src/main.rs", "main.rs", 10, 0, 0)
            .unwrap();
        db.insert_span(f, a1, a3).unwrap();

        let stats = db.prune_snapshots(&[a1, a3]).unwrap();
        assert_eq!(stats.spans_repaired, 2, "both endpoints should count");
        assert_eq!(stats.spans_removed, 0);
        assert_eq!(stats.snapshots_removed, 2);

        let (first, last): (i64, i64) = db
            .conn
            .query_row("SELECT first_snap, last_snap FROM spans", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((first, last), (a2, a2));
        assert_eq!(db.get_files_in_snapshot(a2).unwrap().len(), 1);
    }

    #[test]
    fn upsert_file_updates_when_only_the_size_changed() {
        // Guards the `||` in upsert_file's change detection: with `&&`, or with
        // either comparison inverted, a size-only change is silently dropped and
        // the index keeps reporting the old size forever.
        let db = Database::open(":memory:").unwrap();
        let id = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 10, 100, 0)
            .unwrap();
        let again = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 999, 100, 0)
            .unwrap();
        assert_eq!(id, again, "same path must reuse the row");
        assert_eq!(db.get_file(SERIES_A, "a.txt").unwrap().unwrap().size, 999);
    }

    #[test]
    fn upsert_file_updates_when_only_the_mtime_changed() {
        let db = Database::open(":memory:").unwrap();
        db.upsert_file(SERIES_A, "a.txt", "a.txt", 10, 100, 0)
            .unwrap();
        db.upsert_file(SERIES_A, "a.txt", "a.txt", 10, 555, 0)
            .unwrap();
        assert_eq!(db.get_file(SERIES_A, "a.txt").unwrap().unwrap().mtime, 555);
    }

    #[test]
    fn search_passes_prefix_wildcards_through_to_fts() {
        // `repo*` must reach FTS5 unquoted. If the passthrough condition is
        // inverted the term is quoted, `*` becomes a literal, and prefix search
        // silently returns nothing.
        let db = Database::open(":memory:").unwrap();
        let sid = db
            .insert_snapshot("s", "T1", "src", "/mnt/t/src/s.T1")
            .unwrap();
        let f = db
            .upsert_file(SERIES_A, "report2026.txt", "report2026.txt", 1, 0, 0)
            .unwrap();
        db.insert_span(f, sid, sid).unwrap();
        assert_eq!(db.search("repo*", 10).unwrap().len(), 1);
    }

    #[test]
    fn search_passes_column_filters_through_to_fts() {
        // Exercises the SECOND `||` in the passthrough condition, which the `*`
        // test short-circuits past. `path:deep` is an FTS5 column filter; quoting
        // it would make it a literal phrase and match nothing.
        let db = Database::open(":memory:").unwrap();
        let sid = db
            .insert_snapshot("s", "T1", "src", "/mnt/t/src/s.T1")
            .unwrap();
        let f = db
            .upsert_file(SERIES_A, "deep/dir/alpha.txt", "alpha.txt", 1, 0, 0)
            .unwrap();
        db.insert_span(f, sid, sid).unwrap();
        assert_eq!(db.search("path:deep", 10).unwrap().len(), 1);
    }

    /// N snapshots in ONE series, so span endpoints can be moved onto each other.
    fn one_series(n: usize) -> (Database, Vec<i64>) {
        let db = Database::open(":memory:").unwrap();
        let ids = (0..n)
            .map(|i| {
                db.insert_snapshot(
                    "projA",
                    &format!("T{i}"),
                    "projects",
                    &format!("/mnt/t/projects/projA.T{i}"),
                )
                .unwrap()
            })
            .collect();
        (db, ids)
    }

    #[test]
    fn prune_merges_a_repaired_span_onto_an_overlapping_one() {
        // The production shape that broke a live run: `.Trash-0` held spans
        // (219,221) AND (220,220) in one series, so pruning 219 moved the first
        // span's start onto 220 and hit UNIQUE(file_id, first_snap) = SQLITE 1555.
        // 7,402,503 such overlapping pairs exist in the production index.
        let (db, ids) = one_series(3);
        let (a1, a2, a3) = (ids[0], ids[1], ids[2]);
        let f = db
            .upsert_file(SERIES_A, "\u{2e}Trash-0", "\u{2e}Trash-0", 1, 0, 0)
            .unwrap();
        db.insert_span(f, a1, a3).unwrap();
        db.insert_span(f, a2, a2).unwrap();

        let stats = db
            .prune_snapshots(&[a1])
            .expect("overlapping spans must merge, not violate the primary key");
        assert_eq!(stats.snapshots_removed, 1);
        // Two spans in, one out: the merged-away row counts as a removal.
        assert_eq!(stats.spans_removed, 1);
        assert_eq!(stats.spans_repaired, 1);

        // One merged span covering the union, and the file still resolves in both
        // surviving snapshots.
        let rows: Vec<(i64, i64)> = db
            .conn
            .prepare("SELECT first_snap, last_snap FROM spans ORDER BY first_snap")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows, vec![(a2, a3)], "spans should merge to their union");
        assert_eq!(db.get_files_in_snapshot(a2).unwrap().len(), 1);
        assert_eq!(db.get_files_in_snapshot(a3).unwrap().len(), 1);
    }

    #[test]
    fn prune_merges_two_repaired_spans_landing_on_the_same_start() {
        // Repaired-vs-repaired: both spans lose their start and both resolve to
        // the same survivor. Handled by the GROUP BY rather than the upsert.
        let (db, ids) = one_series(4);
        let (a1, a2, a3, a4) = (ids[0], ids[1], ids[2], ids[3]);
        let f = db.upsert_file(SERIES_A, "x.txt", "x.txt", 1, 0, 0).unwrap();
        db.insert_span(f, a1, a4).unwrap();
        db.insert_span(f, a2, a3).unwrap();

        db.prune_snapshots(&[a1, a2])
            .expect("two repairs onto one start must merge");

        let rows: Vec<(i64, i64)> = db
            .conn
            .prepare("SELECT first_snap, last_snap FROM spans ORDER BY first_snap")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows, vec![(a3, a4)]);
        assert_eq!(db.get_files_in_snapshot(a4).unwrap().len(), 1);
    }

    #[test]
    fn prune_refuses_when_a_span_references_a_missing_snapshot() {
        // bd DAS-Backup-Manager-opd: the production index carries ~15M spans whose
        // endpoints name snapshots that no longer exist. Rewriting such a span
        // re-validates its FKs and aborts the pass minutes in. Fail fast instead,
        // with a diagnosis rather than a raw SqliteFailure.
        let (db, ids) = one_series(3);
        let (a1, a2, a3) = (ids[0], ids[1], ids[2]);
        let f = db.upsert_file(SERIES_A, "x.txt", "x.txt", 1, 0, 0).unwrap();
        db.insert_span(f, a1, a3).unwrap();

        // Manufacture the corruption the way it exists in production: a snapshot
        // row gone while spans still reference it. Requires bypassing the FK
        // enforcement that would otherwise prevent creating this state.
        db.conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        db.conn
            .execute("DELETE FROM snapshots WHERE id = ?1", [a3])
            .unwrap();
        db.conn.pragma_update(None, "foreign_keys", "ON").unwrap();

        let err = db.prune_snapshots(&[a1]).expect_err("must refuse to prune");
        let msg = err.to_string();
        assert!(
            msg.contains("do not exist") && msg.contains("opd"),
            "error should diagnose the cause and name the tracking issue, got: {msg}"
        );

        // And it must refuse WITHOUT having changed anything.
        assert_eq!(
            db.conn
                .query_row("SELECT COUNT(*) FROM spans", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(db.get_snapshot_by_id(a2).is_ok());
    }

    #[test]
    fn prune_of_nothing_changes_nothing() {
        let (db, a1, _b1, a2, _b2) = interleaved_fixture();
        let f = db.upsert_file(SERIES_A, "x", "x", 1, 0, 0).unwrap();
        db.insert_span(f, a1, a2).unwrap();
        let stats = db.prune_snapshots(&[]).unwrap();
        assert_eq!(stats, crate::reconcile::PruneStats::default());
        assert_eq!(db.get_files_in_snapshot(a1).unwrap().len(), 1);
    }

    #[test]
    fn prune_drops_fts_entries_with_the_file() {
        // files_ad trigger keeps files_fts in step — proves search stops serving
        // a purged path, which is cu8's whole point.
        let (db, a1, _b1, a2, _b2) = interleaved_fixture();
        let f = db
            .upsert_file(SERIES_A, "secret.env", "secret.env", 1, 0, 0)
            .unwrap();
        db.insert_span(f, a1, a2).unwrap();
        assert_eq!(db.search("secret.env", 10).unwrap().len(), 1);

        db.prune_snapshots(&[a1, a2]).unwrap();
        assert!(
            db.search("secret.env", 10).unwrap().is_empty(),
            "search still returns a file whose snapshots were pruned"
        );
    }

    #[test]
    fn opens_in_memory() {
        let db = Database::open(":memory:").unwrap();
        assert!(db.conn.is_autocommit());
    }

    #[test]
    fn creates_schema() {
        let db = Database::open(":memory:").unwrap();
        let tables: Vec<String> = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(tables.contains(&"snapshots".to_string()));
        assert!(tables.contains(&"files".to_string()));
        assert!(tables.contains(&"spans".to_string()));
        assert!(tables.contains(&"files_fts".to_string()));
    }

    #[test]
    fn wal_mode() {
        let db = Database::open(":memory:").unwrap();
        let mode: String = db
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        // :memory: databases may report "memory" instead of "wal"
        // For file-based DBs this would be "wal"
        // Accept either for in-memory tests
        assert!(mode == "wal" || mode == "memory");
    }

    #[test]
    fn foreign_keys_enabled() {
        let db = Database::open(":memory:").unwrap();
        let fk: i64 = db
            .conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    const SPR_PRIMARY: &str = "/mnt/backup-22tb/nvme/root-.20261012T0348";
    const SPR_REC: &str = "/mnt/backup-system-recovery-A/nvme/root-.20261012T0348";

    fn spr_db() -> (Database, i64) {
        let db = Database::open(":memory:").unwrap();
        let id = db
            .insert_snapshot("root-", "20261012T0348", "nvme", SPR_PRIMARY)
            .unwrap();
        db.record_snapshot_target(id, "/mnt/backup-system-recovery-A", SPR_REC)
            .unwrap();
        (db, id)
    }

    #[test]
    fn snapshot_path_present_prefers_the_primary_path_when_it_exists() {
        let (db, id) = spr_db();
        let exists = |_: &Path| true;
        assert_eq!(
            db.snapshot_path_present(id, None, &exists)
                .unwrap()
                .as_deref(),
            Some(SPR_PRIMARY)
        );
    }

    #[test]
    fn snapshot_path_present_falls_back_to_a_copy_that_exists() {
        let (db, id) = spr_db();
        let exists = |p: &Path| p.starts_with("/mnt/backup-system-recovery-A");
        assert_eq!(
            db.snapshot_path_present(id, None, &exists)
                .unwrap()
                .as_deref(),
            Some(SPR_REC)
        );
    }

    #[test]
    fn snapshot_path_present_prefers_own_target_in_recovery() {
        // Review focus 4: primary present but stale beside a booted recovery drive.
        let (db, id) = spr_db();
        let exists = |_: &Path| true;
        assert_eq!(
            db.snapshot_path_present(id, Some("/mnt/backup-system-recovery-A"), &exists)
                .unwrap()
                .as_deref(),
            Some(SPR_REC)
        );
    }

    #[test]
    fn snapshot_path_present_preferred_copy_missing_falls_to_primary() {
        let (db, id) = spr_db();
        let exists = |p: &Path| p.starts_with("/mnt/backup-22tb");
        assert_eq!(
            db.snapshot_path_present(id, Some("/mnt/backup-system-recovery-A"), &exists)
                .unwrap()
                .as_deref(),
            Some(SPR_PRIMARY)
        );
    }

    #[test]
    fn snapshot_path_present_is_none_when_no_copy_exists() {
        let (db, id) = spr_db();
        let exists = |_: &Path| false;
        assert_eq!(db.snapshot_path_present(id, None, &exists).unwrap(), None);
    }

    #[test]
    fn snapshot_path_present_unknown_id_is_none() {
        let (db, _) = spr_db();
        let exists = |_: &Path| true;
        assert_eq!(db.snapshot_path_present(404, None, &exists).unwrap(), None);
    }

    #[test]
    fn insert_snapshot() {
        let db = Database::open(":memory:").unwrap();
        let id = db
            .insert_snapshot(
                "root",
                "20260221T0304",
                "nvme",
                "/mnt/backup/nvme/root.20260221T0304",
            )
            .unwrap();
        assert!(id > 0);
    }

    #[test]
    fn get_snapshot_by_path() {
        let db = Database::open(":memory:").unwrap();
        db.insert_snapshot(
            "root",
            "20260221T0304",
            "nvme",
            "/mnt/backup/nvme/root.20260221T0304",
        )
        .unwrap();
        let snap = db
            .get_snapshot("/mnt/backup/nvme/root.20260221T0304")
            .unwrap()
            .unwrap();
        assert_eq!(snap.name, "root");
        assert_eq!(snap.ts, "20260221T0304");
        assert_eq!(snap.source, "nvme");
    }

    #[test]
    fn snapshot_exists() {
        let db = Database::open(":memory:").unwrap();
        db.insert_snapshot(
            "root",
            "20260221T0304",
            "nvme",
            "/mnt/backup/nvme/root.20260221T0304",
        )
        .unwrap();
        assert!(
            db.snapshot_exists("/mnt/backup/nvme/root.20260221T0304")
                .unwrap()
        );
        assert!(!db.snapshot_exists("/mnt/backup/nvme/nonexistent").unwrap());
    }

    #[test]
    fn list_snapshots() {
        let db = Database::open(":memory:").unwrap();
        db.insert_snapshot(
            "root",
            "20260220T0300",
            "nvme",
            "/mnt/backup/nvme/root.20260220T0300",
        )
        .unwrap();
        db.insert_snapshot(
            "root",
            "20260221T0300",
            "nvme",
            "/mnt/backup/nvme/root.20260221T0300",
        )
        .unwrap();
        db.insert_snapshot(
            "home",
            "20260221T0300",
            "nvme",
            "/mnt/backup/nvme/home.20260221T0300",
        )
        .unwrap();
        let snaps = db.list_snapshots().unwrap();
        assert_eq!(snaps.len(), 3);
        assert_eq!(snaps[0].ts, "20260220T0300"); // ordered by ts
    }

    #[test]
    fn upsert_file_new() {
        let db = Database::open(":memory:").unwrap();
        let id = db
            .upsert_file(SERIES_A, "home/user/.zshrc", ".zshrc", 1024, 1708500000, 0)
            .unwrap();
        assert!(id > 0);
    }

    #[test]
    fn get_file_by_path() {
        let db = Database::open(":memory:").unwrap();
        db.upsert_file(SERIES_A, "home/user/.zshrc", ".zshrc", 1024, 1708500000, 0)
            .unwrap();
        let f = db.get_file(SERIES_A, "home/user/.zshrc").unwrap().unwrap();
        assert_eq!(f.name, ".zshrc");
        assert_eq!(f.size, 1024);
    }

    #[test]
    fn upsert_file_unchanged() {
        let db = Database::open(":memory:").unwrap();
        let id1 = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 100, 1000, 0)
            .unwrap();
        let id2 = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 100, 1000, 0)
            .unwrap();
        assert_eq!(id1, id2);
    }

    #[test]
    fn upsert_file_changed() {
        let db = Database::open(":memory:").unwrap();
        let id1 = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 100, 1000, 0)
            .unwrap();
        let id2 = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 200, 2000, 0)
            .unwrap();
        assert_eq!(id1, id2);
        let f = db.get_file(SERIES_A, "a.txt").unwrap().unwrap();
        assert_eq!(f.size, 200);
        assert_eq!(f.mtime, 2000);
    }

    #[test]
    fn insert_span() {
        let db = Database::open(":memory:").unwrap();
        let snap_id = db
            .insert_snapshot("root", "20260221T0304", "nvme", "/snap1")
            .unwrap();
        let file_id = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 100, 1000, 0)
            .unwrap();
        db.insert_span(file_id, snap_id, snap_id).unwrap();
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM spans WHERE file_id = ?1",
                [file_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn extend_span() {
        let db = Database::open(":memory:").unwrap();
        let s1 = db
            .insert_snapshot("root", "20260220T0300", "nvme", "/snap1")
            .unwrap();
        let s2 = db
            .insert_snapshot("root", "20260221T0300", "nvme", "/snap2")
            .unwrap();
        let fid = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 100, 1000, 0)
            .unwrap();
        db.insert_span(fid, s1, s1).unwrap();
        let extended = db.extend_span(fid, s1, s2).unwrap();
        assert!(extended);
        let last: i64 = db
            .conn
            .query_row(
                "SELECT last_snap FROM spans WHERE file_id = ?1 AND first_snap = ?2",
                rusqlite::params![fid, s1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(last, s2);
    }

    #[test]
    fn extend_span_fails_when_no_match() {
        let db = Database::open(":memory:").unwrap();
        let s1 = db
            .insert_snapshot("root", "20260220T0300", "nvme", "/snap1")
            .unwrap();
        let s3 = db
            .insert_snapshot("root", "20260222T0300", "nvme", "/snap3")
            .unwrap();
        let fid = db
            .upsert_file(SERIES_A, "a.txt", "a.txt", 100, 1000, 0)
            .unwrap();
        db.insert_span(fid, s1, s1).unwrap();
        let extended = db.extend_span(fid, s3, s3).unwrap();
        assert!(!extended);
    }

    fn setup_search_db() -> Database {
        let db = Database::open(":memory:").unwrap();
        let s1 = db
            .insert_snapshot("root", "20260220T0300", "nvme", "/snap1")
            .unwrap();
        let f1 = db
            .upsert_file(SERIES_A, "docs/report.pdf", "report.pdf", 1000, 100, 0)
            .unwrap();
        let f2 = db
            .upsert_file(SERIES_A, "photos/photo.jpg", "photo.jpg", 2000, 200, 0)
            .unwrap();
        let f3 = db
            .upsert_file(
                SERIES_A,
                "docs/annual-report.docx",
                "annual-report.docx",
                3000,
                300,
                0,
            )
            .unwrap();
        db.insert_span(f1, s1, s1).unwrap();
        db.insert_span(f2, s1, s1).unwrap();
        db.insert_span(f3, s1, s1).unwrap();
        db
    }

    #[test]
    fn fts5_search_by_name() {
        let db = setup_search_db();
        let results = db.search("report", 50).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn fts5_search_by_path() {
        let db = setup_search_db();
        let results = db.search("photos", 50).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "photo.jpg");
    }

    #[test]
    fn fts5_prefix_search() {
        let db = setup_search_db();
        let results = db.search("rep*", 50).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn fts5_no_results() {
        let db = setup_search_db();
        let results = db.search("nonexistent", 50).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn search_with_snapshot_info() {
        let db = setup_search_db();
        let results = db.search("report.pdf", 50).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].first_snap, "root.20260220T0300");
        assert_eq!(results[0].last_snap, "root.20260220T0300");
    }

    // -----------------------------------------------------------------
    // backup_runs table tests
    // -----------------------------------------------------------------

    #[test]
    fn insert_and_get_backup_run() {
        let db = Database::open(":memory:").unwrap();
        let ts = 1709000000_i64;
        let id = db
            .insert_backup_run(&NewBackupRun {
                timestamp: ts,
                success: true,
                mode: "incremental",
                snaps_created: Some(5),
                snaps_sent: Some(5),
                bytes_sent: Some(1_073_741_824),
                duration_secs: 3600,
                errors: &[],
            })
            .unwrap();
        assert!(id > 0);

        let history = db.get_backup_history(10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, id);
        assert_eq!(history[0].timestamp, ts);
        assert!(history[0].success);
        assert_eq!(history[0].mode, "incremental");
        assert_eq!(history[0].snaps_created, Some(5));
        assert_eq!(history[0].snaps_sent, Some(5));
        assert_eq!(history[0].bytes_sent, Some(1_073_741_824));
        assert_eq!(history[0].duration_secs, 3600);
        assert!(history[0].errors.is_empty());
    }

    #[test]
    fn backup_run_with_errors() {
        let db = Database::open(":memory:").unwrap();
        let errors = vec!["btrbk failed".to_string(), "target offline".to_string()];
        let id = db
            .insert_backup_run(&NewBackupRun {
                timestamp: 1709000000,
                success: false,
                mode: "full",
                snaps_created: Some(2),
                snaps_sent: Some(0),
                bytes_sent: Some(0),
                duration_secs: 60,
                errors: &errors,
            })
            .unwrap();

        let history = db.get_backup_history(10).unwrap();
        assert_eq!(history.len(), 1);
        assert!(!history[0].success);
        assert_eq!(history[0].errors.len(), 2);
        assert_eq!(history[0].errors[0], "btrbk failed");
        assert_eq!(history[0].errors[1], "target offline");
        assert_eq!(history[0].id, id);
    }

    #[test]
    fn the_newest_successful_run_passes_over_a_later_failed_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        assert_eq!(newest_successful_run_read_only(&path), Ok(None), "no file");
        let db = Database::open(&path).unwrap();
        assert_eq!(newest_successful_run_read_only(&path), Ok(None), "no run");
        for (timestamp, success) in [(100, true), (200, false)] {
            db.insert_backup_run(&NewBackupRun {
                timestamp,
                success,
                mode: "incremental",
                snaps_created: Some(1),
                snaps_sent: Some(1),
                bytes_sent: Some(1),
                duration_secs: 1,
                errors: &[],
            })
            .unwrap();
        }
        assert_eq!(newest_successful_run_read_only(&path), Ok(Some(100)));
        assert_eq!(newest_backup_run_read_only(&path), Ok(Some(200)));
        // A file that is no database is an error, never "no backup yet".
        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, "not a database").unwrap();
        assert!(newest_successful_run_read_only(&junk).is_err());
    }

    #[test]
    fn backup_history_ordered_newest_first() {
        let db = Database::open(":memory:").unwrap();
        db.insert_backup_run(&NewBackupRun {
            timestamp: 1709000000,
            success: true,
            mode: "incremental",
            snaps_created: Some(1),
            snaps_sent: Some(1),
            bytes_sent: Some(100),
            duration_secs: 10,
            errors: &[],
        })
        .unwrap();
        db.insert_backup_run(&NewBackupRun {
            timestamp: 1709100000,
            success: true,
            mode: "full",
            snaps_created: Some(5),
            snaps_sent: Some(5),
            bytes_sent: Some(500),
            duration_secs: 60,
            errors: &[],
        })
        .unwrap();
        let errs = vec!["fail".to_string()];
        db.insert_backup_run(&NewBackupRun {
            timestamp: 1709200000,
            success: false,
            mode: "incremental",
            snaps_created: Some(0),
            snaps_sent: Some(0),
            bytes_sent: Some(0),
            duration_secs: 5,
            errors: &errs,
        })
        .unwrap();

        let history = db.get_backup_history(10).unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].timestamp, 1709200000); // newest first
        assert_eq!(history[1].timestamp, 1709100000);
        assert_eq!(history[2].timestamp, 1709000000);
    }

    #[test]
    fn backup_history_respects_limit() {
        let db = Database::open(":memory:").unwrap();
        for i in 0..5 {
            db.insert_backup_run(&NewBackupRun {
                timestamp: 1709000000 + i * 86400,
                success: true,
                mode: "incremental",
                snaps_created: Some(1),
                snaps_sent: Some(1),
                bytes_sent: Some(100),
                duration_secs: 10,
                errors: &[],
            })
            .unwrap();
        }
        let history = db.get_backup_history(3).unwrap();
        assert_eq!(history.len(), 3);
    }

    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-6wt — schema 4: an unknown run count is NULL
    // -----------------------------------------------------------------

    fn run_with_counts(created: Option<u64>, sent: Option<u64>) -> NewBackupRun<'static> {
        NewBackupRun {
            timestamp: 1_791_000_000,
            success: false,
            mode: "incremental",
            snaps_created: created,
            snaps_sent: sent,
            bytes_sent: Some(0),
            duration_secs: 516,
            errors: &[],
        }
    }

    #[test]
    fn an_unknown_count_is_stored_as_null_and_a_zero_as_zero() {
        let db = Database::open(":memory:").unwrap();
        let unknown = db.insert_backup_run(&run_with_counts(None, None)).unwrap();
        let zero = db
            .insert_backup_run(&run_with_counts(Some(0), Some(0)))
            .unwrap();
        let counted = db
            .insert_backup_run(&run_with_counts(Some(53), Some(94)))
            .unwrap();

        let stored: Vec<(i64, Option<i64>, Option<i64>)> = db
            .conn
            .prepare("SELECT id, snaps_created, snaps_sent FROM backup_runs ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            stored,
            vec![
                (unknown, None, None),
                (zero, Some(0), Some(0)),
                (counted, Some(53), Some(94))
            ]
        );

        let read: Vec<(i64, Option<u64>, Option<u64>)> = db
            .get_backup_history(10)
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.snaps_created, r.snaps_sent))
            .collect();
        assert_eq!(read.len(), 3);
        assert!(read.contains(&(unknown, None, None)), "{read:?}");
        assert!(read.contains(&(zero, Some(0), Some(0))), "{read:?}");
        assert!(read.contains(&(counted, Some(53), Some(94))), "{read:?}");
    }

    #[test]
    fn a_count_too_large_to_store_is_refused_not_wrapped() {
        let db = Database::open(":memory:").unwrap();
        let too_big = u64::try_from(i64::MAX).unwrap() + 1;
        assert!(
            db.insert_backup_run(&run_with_counts(Some(too_big), Some(0)))
                .is_err()
        );
        assert!(
            db.insert_backup_run(&run_with_counts(Some(0), Some(too_big)))
                .is_err()
        );
        let biggest = u64::try_from(i64::MAX).unwrap();
        db.insert_backup_run(&run_with_counts(Some(biggest), Some(1)))
            .unwrap();
        let history = db.get_backup_history(10).unwrap();
        assert_eq!(history.len(), 1, "a refused run must not leave a row");
        assert_eq!(
            (history[0].snaps_created, history[0].snaps_sent),
            (Some(biggest), Some(1))
        );
    }

    #[test]
    fn a_negative_count_read_back_is_an_error_not_a_count() {
        // The CHECK keeps one out; a row written around it must not read as
        // a huge count, nor as "unknown".
        let db = Database::open(":memory:").unwrap();
        db.conn
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO backup_runs (timestamp, snaps_created, snaps_sent) VALUES (1, 3, -1)",
                [],
            )
            .unwrap();
        let err = db.get_backup_history(10).unwrap_err();
        assert!(
            matches!(err, rusqlite::Error::IntegralValueOutOfRange(5, -1)),
            "{err:?}"
        );
    }

    /// `backup_runs` exactly as schema 3 created it (`SCHEMA_SQL` at 0e2ccb1).
    const V3_BACKUP_RUNS: &str = "
        CREATE TABLE backup_runs (
            id              INTEGER PRIMARY KEY,
            timestamp       INTEGER NOT NULL,
            success         INTEGER NOT NULL DEFAULT 0,
            mode            TEXT NOT NULL DEFAULT 'incremental',
            snaps_created   INTEGER NOT NULL DEFAULT 0,
            snaps_sent      INTEGER NOT NULL DEFAULT 0,
            bytes_sent      INTEGER NOT NULL DEFAULT 0,
            duration_secs   INTEGER NOT NULL DEFAULT 0,
            errors          TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX idx_backup_runs_ts ON backup_runs(timestamp);";

    /// One `backup_runs` row, every column, as plain SQL reads it.
    #[derive(Debug, Clone, PartialEq)]
    struct RunRow {
        id: i64,
        timestamp: i64,
        success: i64,
        mode: String,
        snaps_created: Option<i64>,
        snaps_sent: Option<i64>,
        bytes_sent: Option<i64>,
        duration_secs: i64,
        errors: String,
    }

    #[allow(clippy::too_many_arguments)]
    fn run_row(
        id: i64,
        timestamp: i64,
        success: i64,
        mode: &str,
        snaps_created: Option<i64>,
        snaps_sent: Option<i64>,
        bytes_sent: i64,
        duration_secs: i64,
        errors: &str,
    ) -> RunRow {
        RunRow {
            id,
            timestamp,
            success,
            mode: mode.into(),
            snaps_created,
            snaps_sent,
            bytes_sent: Some(bytes_sent),
            duration_secs,
            errors: errors.into(),
        }
    }

    fn run_rows(conn: &Connection) -> Vec<RunRow> {
        conn.prepare(
            "SELECT id, timestamp, success, mode, snaps_created, snaps_sent,
                    bytes_sent, duration_secs, errors
             FROM backup_runs ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok(RunRow {
                id: r.get(0)?,
                timestamp: r.get(1)?,
                success: r.get(2)?,
                mode: r.get(3)?,
                snaps_created: r.get(4)?,
                snaps_sent: r.get(5)?,
                bytes_sent: r.get(6)?,
                duration_secs: r.get(7)?,
                errors: r.get(8)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The runs a v3 database could hold: ids with gaps, as production has
    /// after deletions; a measured zero; a failed full run; and the one row a
    /// v3 table can hold for "unknown", the -1 sentinel, which only a
    /// hand-written INSERT could have put there (record-run refused it).
    fn v3_runs() -> Vec<RunRow> {
        vec![
            run_row(5, 1_000, 1, "incremental", Some(0), Some(0), 0, 12, ""),
            run_row(
                9,
                2_000,
                0,
                "full",
                Some(53),
                Some(94),
                4_096,
                516,
                "btrbk: exit code 10\nusb_link: negotiated 480 Mbit/s",
            ),
            run_row(289, 3_000, 1, "incremental", Some(41), Some(41), 1, 300, ""),
            run_row(290, 4_000, 0, "incremental", Some(-1), Some(-1), 0, 30, "x"),
        ]
    }

    /// A schema-3 database at `path`: every other table as `SCHEMA_SQL` makes
    /// it (none of them changed in v4), `backup_runs` in its v3 form holding
    /// `runs`, a snapshot with a file, span and target row so referential
    /// integrity has something to check afterwards, a capacity sample, and the
    /// stamp at 3.
    fn v3_fixture(path: &Path, runs: &[RunRow], extra_sql: &str) {
        old_fixture(path, V3_BACKUP_RUNS, 3, runs, extra_sql);
    }

    /// `backup_runs` exactly as schemas 4 and 5 created it: counts nullable,
    /// `bytes_sent` still NOT NULL (`SCHEMA_SQL` at 9dbdf3db).
    const V5_BACKUP_RUNS: &str = "
        CREATE TABLE backup_runs (
            id              INTEGER PRIMARY KEY,
            timestamp       INTEGER NOT NULL,
            success         INTEGER NOT NULL DEFAULT 0,
            mode            TEXT NOT NULL DEFAULT 'incremental',
            snaps_created   INTEGER CHECK (snaps_created >= 0),
            snaps_sent      INTEGER CHECK (snaps_sent >= 0),
            bytes_sent      INTEGER NOT NULL DEFAULT 0,
            duration_secs   INTEGER NOT NULL DEFAULT 0,
            errors          TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX idx_backup_runs_ts ON backup_runs(timestamp);";

    /// A database at `path` stamped `version`, whose `backup_runs` is
    /// `table_sql` holding `runs`; every other table as `SCHEMA_SQL` makes it.
    fn old_fixture(path: &Path, table_sql: &str, version: i64, runs: &[RunRow], extra_sql: &str) {
        drop(Database::open(path).unwrap());
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!("DROP TABLE backup_runs; {table_sql}"))
            .unwrap();
        for r in runs {
            conn.execute(
                "INSERT INTO backup_runs (id, timestamp, success, mode, snaps_created,
                     snaps_sent, bytes_sent, duration_secs, errors)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    r.id,
                    r.timestamp,
                    r.success,
                    r.mode,
                    r.snaps_created,
                    r.snaps_sent,
                    r.bytes_sent,
                    r.duration_secs,
                    r.errors
                ],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO snapshots (id, name, ts, source, path, indexed_at)
                 VALUES (1, 'root-', '20261002T0300', 'nvme', '/mnt/t/nvme/root-.20261002T0300', 1);
             INSERT INTO files (id, series, path, name, size, mtime, type)
                 VALUES (1, 'root-\u{1f}nvme', 'etc/fstab', 'fstab', 7, 1, 0);
             INSERT INTO spans (file_id, first_snap, last_snap) VALUES (1, 1, 1);
             INSERT INTO snapshot_targets (snapshot_id, target_root, path)
                 VALUES (1, '/mnt/t', '/mnt/t/nvme/root-.20261002T0300');
             INSERT INTO target_usage (timestamp, target_label, total_bytes, used_bytes, snapshot_count)
                 VALUES (4000, 'primary-22tb', 22, 5, 150);",
        )
        .unwrap();
        conn.execute_batch(extra_sql).unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
    }

    /// `notnull` of `bytes_sent`, as `PRAGMA table_info` reports it.
    fn bytes_not_null(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT \"notnull\" FROM pragma_table_info('backup_runs') WHERE name = 'bytes_sent'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn migrating_v5_makes_bytes_sent_nullable_and_keeps_every_run() {
        // A run stopped while btrbk ran has no second usage reading: its bytes
        // are unknown, which a NOT NULL column could only store as 0, a
        // measured nothing (bd DAS-Backup-Manager-3lpr).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.db");
        let mut runs = v3_runs();
        runs[3].snaps_created = None;
        runs[3].snaps_sent = None;
        old_fixture(&path, V5_BACKUP_RUNS, 5, &runs, "");

        let db = Database::open(&path).expect("a v5 database must open and migrate");

        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(bytes_not_null(&db.conn), 0, "bytes_sent must be nullable");
        assert_eq!(counts_not_null(&db.conn), vec![0, 0]);
        // Every row as it was: a stored 0 stays 0 — the migration cannot tell
        // a measured nothing from an old unknown, so it changes neither.
        assert_eq!(run_rows(&db.conn), runs);
        assert!(
            db.conn
                .prepare("SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_backup_runs_ts' AND tbl_name = 'backup_runs'")
                .unwrap()
                .exists([])
                .unwrap(),
            "the timestamp index must be back on the new table"
        );
        db.conn
            .execute(
                "INSERT INTO backup_runs (timestamp, bytes_sent) VALUES (5000, NULL)",
                [],
            )
            .expect("an unknown byte count must be storable");
        assert!(
            db.conn
                .execute(
                    "INSERT INTO backup_runs (timestamp, bytes_sent) VALUES (6000, -1)",
                    []
                )
                .is_err(),
            "a negative byte count must be refused"
        );
        drop(db);
        let db = Database::open(&path).expect("second open");
        assert_eq!(
            db.conn.total_changes(),
            0,
            "a second open must write no row"
        );
    }

    fn user_version(conn: &Connection) -> i64 {
        conn.pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    /// `notnull` of the two count columns, as `PRAGMA table_info` reports it.
    fn counts_not_null(conn: &Connection) -> Vec<i64> {
        conn.prepare(
            "SELECT \"notnull\" FROM pragma_table_info('backup_runs')
             WHERE name IN ('snaps_created', 'snaps_sent') ORDER BY cid",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The page backup_runs' b-tree starts on: a rebuild moves it.
    fn backup_runs_rootpage(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = 'backup_runs'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn migrating_v3_keeps_every_run_and_id_and_makes_only_the_unknown_null() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        v3_fixture(&path, &v3_runs(), "");

        let db = Database::open(&path).expect("a v3 database must open and migrate");

        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(
            counts_not_null(&db.conn),
            vec![0, 0],
            "counts must be nullable"
        );
        // Every run, every id and every value as it was, the measured zero
        // included — except the -1 sentinel, which becomes NULL.
        let mut want = v3_runs();
        want[3].snaps_created = None;
        want[3].snaps_sent = None;
        assert_eq!(run_rows(&db.conn), want);
        // Nothing else touched, and nothing left dangling.
        let others: (i64, i64, i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM snapshots), (SELECT COUNT(*) FROM files),
                        (SELECT COUNT(*) FROM spans), (SELECT COUNT(*) FROM snapshot_targets),
                        (SELECT COUNT(*) FROM target_usage)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(others, (1, 1, 1, 1, 1));
        let violations = db
            .conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |_| Ok(()))
            .unwrap()
            .count();
        assert_eq!(violations, 0, "the migration must not break a reference");
        assert!(
            db.conn
                .prepare("SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_backup_runs_ts' AND tbl_name = 'backup_runs'")
                .unwrap()
                .exists([])
                .unwrap(),
            "the timestamp index must be back on the new table"
        );
        let leftovers = db
            .conn
            .prepare("SELECT 1 FROM sqlite_master WHERE name LIKE 'backup_runs_%'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(!leftovers, "no half-built table may remain");
        // The id space carries on where it was.
        db.conn
            .execute(
                "INSERT INTO backup_runs (timestamp, snaps_created, snaps_sent) VALUES (5000, NULL, NULL)",
                [],
            )
            .unwrap();
        assert_eq!(db.conn.last_insert_rowid(), 291);
        // And a sentinel cannot come back.
        let refused = db.conn.execute(
            "INSERT INTO backup_runs (timestamp, snaps_created, snaps_sent) VALUES (6000, -1, 0)",
            [],
        );
        assert!(refused.is_err(), "a negative count must be refused");
    }

    #[test]
    fn opening_a_migrated_database_again_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        v3_fixture(&path, &v3_runs(), "");
        let (rows, root) = {
            let db = Database::open(&path).unwrap();
            (run_rows(&db.conn), backup_runs_rootpage(&db.conn))
        };

        let db = Database::open(&path).expect("second open");
        assert_eq!(
            db.conn.total_changes(),
            0,
            "a second open must write no row"
        );
        assert_eq!(run_rows(&db.conn), rows);
        assert_eq!(
            backup_runs_rootpage(&db.conn),
            root,
            "rebuilt a second time"
        );
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
    }

    #[test]
    fn a_stamp_left_behind_does_not_rebuild_the_table_again() {
        // The table is rebuilt in its own transaction and the stamp comes after
        // it: a crash in between, or `rebuild_content_tables` resetting the
        // stamp to 0, must find the new table and leave it alone.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        v3_fixture(&path, &v3_runs(), "");
        let (rows, root) = {
            let db = Database::open(&path).unwrap();
            (run_rows(&db.conn), backup_runs_rootpage(&db.conn))
        };
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 3i64)
            .unwrap();

        let db = Database::open(&path).expect("reopen at stamp 3");
        assert_eq!(db.conn.total_changes(), 0);
        assert_eq!(backup_runs_rootpage(&db.conn), root);
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);

        db.rebuild_content_tables().unwrap();
        assert_eq!(backup_runs_rootpage(&db.conn), root);
        assert_eq!(run_rows(&db.conn), rows, "history must survive a rebuild");
    }

    #[test]
    fn a_migration_that_fails_part_way_leaves_the_v3_table_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        // Rows wide enough that copying them needs more pages than the new
        // table's root page alone.
        let wide: Vec<RunRow> = (1..=8)
            .map(|i| {
                run_row(
                    i,
                    i * 100,
                    1,
                    "incremental",
                    Some(i),
                    Some(i),
                    0,
                    1,
                    &"e".repeat(3_000),
                )
            })
            .collect();
        v3_fixture(&path, &wide, "");
        {
            let conn = Connection::open(&path).unwrap();
            let pages: i64 = conn
                .pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap();
            // Room for one more page: the new table can be created, its rows
            // cannot be copied into it.
            conn.pragma_update(None, "max_page_count", pages + 1)
                .unwrap();
            let err = Database::migrate(&conn).expect_err("the copy must run out of room");
            assert!(err.to_string().contains("full"), "{err}");
        }

        let conn = Connection::open(&path).unwrap();
        assert_eq!(user_version(&conn), 3, "the stamp must not move");
        assert_eq!(counts_not_null(&conn), vec![1, 1], "still the v3 table");
        assert_eq!(run_rows(&conn), wide, "every run as it was");
        let leftovers = conn
            .prepare("SELECT 1 FROM sqlite_master WHERE name LIKE 'backup_runs_%'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(!leftovers, "no half-built table may remain");
        drop(conn);
        // And a later open, with room, migrates it.
        let db = Database::open(&path).unwrap();
        assert_eq!(counts_not_null(&db.conn), vec![0, 0]);
        assert_eq!(run_rows(&db.conn), wide);
    }

    #[test]
    fn a_view_and_a_trigger_on_backup_runs_survive_the_migration() {
        // Neither is in our schema; both are what an operator might add, and the
        // view would otherwise fail the rename ("error in view …: no such table").
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        v3_fixture(
            &path,
            &v3_runs(),
            "CREATE VIEW recent_runs AS SELECT id, snaps_created FROM backup_runs;
             CREATE TABLE run_log (run_id INTEGER);
             CREATE TRIGGER log_run AFTER INSERT ON backup_runs
                 BEGIN INSERT INTO run_log (run_id) VALUES (new.id); END;",
        );

        let db = Database::open(&path).expect("migrates with a view and a trigger present");
        assert_eq!(counts_not_null(&db.conn), vec![0, 0]);
        let through_view: Vec<(i64, Option<i64>)> = db
            .conn
            .prepare("SELECT id, snaps_created FROM recent_runs ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            through_view,
            vec![(5, Some(0)), (9, Some(53)), (289, Some(41)), (290, None)]
        );
        db.conn
            .execute("INSERT INTO backup_runs (timestamp) VALUES (9000)", [])
            .unwrap();
        let logged: i64 = db
            .conn
            .query_row("SELECT run_id FROM run_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(logged, 291, "the trigger must still fire on the new table");
        let legacy: i64 = db
            .conn
            .pragma_query_value(None, "legacy_alter_table", |r| r.get(0))
            .unwrap();
        assert_eq!(legacy, 0, "legacy_alter_table must be put back");
    }

    #[test]
    fn refuses_to_rebuild_a_backup_runs_another_table_references() {
        // Rebuilding drops the table, which would cascade into, or break, any
        // row that references it. Nothing in our schema does; if something
        // does, stop and say so rather than guess.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        v3_fixture(
            &path,
            &v3_runs(),
            "CREATE TABLE run_notes (
                 run_id INTEGER REFERENCES backup_runs(id) ON DELETE CASCADE, note TEXT);
             INSERT INTO run_notes VALUES (9, 'drive A pulled');",
        );

        let err = Database::open(&path).err().expect("must refuse");
        assert!(err.to_string().contains("run_notes"), "{err}");
        let conn = Connection::open(&path).unwrap();
        assert_eq!(user_version(&conn), 3);
        assert_eq!(counts_not_null(&conn), vec![1, 1]);
        assert_eq!(run_rows(&conn), v3_runs());
        let note: String = conn
            .query_row("SELECT note FROM run_notes WHERE run_id = 9", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(note, "drive A pulled");
    }

    #[test]
    fn refuses_to_rebuild_a_backup_runs_with_a_column_v3_never_had() {
        // The rebuild copies the columns it knows; one it does not know would be
        // dropped with its data.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        v3_fixture(
            &path,
            &v3_runs(),
            "ALTER TABLE backup_runs ADD COLUMN host TEXT;
             UPDATE backup_runs SET host = 'workstation';",
        );

        let err = Database::open(&path).err().expect("must refuse");
        assert!(err.to_string().contains("host"), "{err}");
        let conn = Connection::open(&path).unwrap();
        assert_eq!(user_version(&conn), 3);
        let hosts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM backup_runs WHERE host = 'workstation'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hosts, 4);
    }

    // -----------------------------------------------------------------
    // target_usage table tests
    // -----------------------------------------------------------------

    #[test]
    fn insert_and_get_target_usage() {
        let db = Database::open(":memory:").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let id = db
            .insert_target_usage(
                now,
                "primary-22tb",
                22_000_000_000_000,
                5_000_000_000_000,
                150,
            )
            .unwrap();
        assert!(id > 0);

        let usage = db.get_target_usage_history("primary-22tb", 30).unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].target_label, "primary-22tb");
        assert_eq!(usage[0].total_bytes, 22_000_000_000_000);
        assert_eq!(usage[0].used_bytes, 5_000_000_000_000);
        assert_eq!(usage[0].snapshot_count, 150);
    }

    #[test]
    fn target_usage_filters_by_label() {
        let db = Database::open(":memory:").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        db.insert_target_usage(
            now,
            "primary-22tb",
            22_000_000_000_000,
            5_000_000_000_000,
            150,
        )
        .unwrap();
        db.insert_target_usage(
            now,
            "system-recovery-B-2tb",
            2_000_000_000_000,
            500_000_000_000,
            7,
        )
        .unwrap();

        let primary = db.get_target_usage_history("primary-22tb", 30).unwrap();
        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].target_label, "primary-22tb");

        let system = db
            .get_target_usage_history("system-recovery-B-2tb", 30)
            .unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0].target_label, "system-recovery-B-2tb");
    }

    #[test]
    fn target_usage_ordered_by_timestamp() {
        let db = Database::open(":memory:").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        db.insert_target_usage(now - 86400, "test", 100, 50, 5)
            .unwrap();
        db.insert_target_usage(now, "test", 100, 60, 6).unwrap();
        db.insert_target_usage(now - 172800, "test", 100, 40, 4)
            .unwrap();

        let usage = db.get_target_usage_history("test", 30).unwrap();
        assert_eq!(usage.len(), 3);
        // Should be ordered oldest first (ASC)
        assert!(usage[0].timestamp < usage[1].timestamp);
        assert!(usage[1].timestamp < usage[2].timestamp);
    }

    // -----------------------------------------------------------------
    // Schema 5: subvolume coverage (bd DAS-Backup-Manager-sp78.1)
    // -----------------------------------------------------------------

    const COVERAGE_TABLES: [&str; 3] = ["coverage_accepted", "coverage_baseline", "coverage_state"];

    fn tables(conn: &Connection) -> Vec<String> {
        conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'coverage_%'
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn cov_row(subvolume: &str, target: &str, dropped: bool) -> CoverageRow {
        CoverageRow {
            volume: "/ssd".into(),
            subvolume: subvolume.into(),
            target: target.into(),
            target_identity: Some("SERIAL01".into()),
            source_label: "ssd".into(),
            first_covered: "2026-10-01".into(),
            last_covered: "2026-10-01".into(),
            dropped_since: dropped.then(|| "2026-10-02".into()),
            dropped_checks: u32::from(dropped),
            drop_rule: dropped.then(|| "excluded".into()),
            subvol_uuid: None,
            volume_uuid: None,
        }
    }

    fn state(checks: u32) -> CoverageState {
        CoverageState {
            first_recorded: "2026-10-01".into(),
            last_recorded: "2026-10-02".into(),
            checks,
        }
    }

    /// A database holding `rows`, as a recorded check leaves it.
    fn seeded(path: &Path, rows: Vec<CoverageRow>) -> Database {
        let db = Database::open(path).unwrap();
        db.record_coverage(|_| ((), rows, state(2))).unwrap();
        db
    }

    #[test]
    fn a_new_database_is_at_the_current_schema_with_the_coverage_tables() {
        let db = Database::open(":memory:").unwrap();
        assert_eq!(SCHEMA_VERSION, 9);
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(tables(&db.conn), COVERAGE_TABLES);
        assert_eq!(
            db.coverage_baseline().unwrap(),
            None,
            "no check recorded yet"
        );
        assert!(db.coverage_accepted().unwrap().is_empty());
    }

    /// A schema-4 database: what this binary's predecessor left. Every
    /// earlier step re-runs on it and changes nothing; the stamp moves.
    #[test]
    fn a_v4_database_migrates_to_current_keeping_its_history_and_a_second_open_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4.db");
        v3_fixture(&path, &v3_runs(), "");
        drop(Database::open(&path).unwrap());
        let runs = {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP TABLE coverage_state; DROP TABLE coverage_baseline;
                 DROP TABLE coverage_accepted;",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 4i64).unwrap();
            run_rows(&conn)
        };
        let db = Database::open(&path).expect("a v4 database opens");
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(tables(&db.conn), COVERAGE_TABLES);
        assert_eq!(run_rows(&db.conn), runs, "history survives the migration");
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(db.conn.total_changes(), 0, "a second open writes nothing");
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
    }

    /// What a schema-4 binary does to a schema-5 database: it runs its own
    /// schema (`SCHEMA_SQL` stands in: its `IF NOT EXISTS` changes no
    /// existing table), returns at its `version >=
    /// 4`, records runs; its `rebuild_content_tables` resets the stamp and
    /// stamps 4. None of it touches coverage, and this binary then finds
    /// the coverage rows where they were. A schema-5 binary on a schema-6
    /// database does the same and stamps 5; the next open here re-runs the
    /// nullable rebuild, idempotent by the table's shape.
    #[test]
    fn an_older_binary_on_a_v5_database_works_and_leaves_coverage_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.db");
        drop(seeded(
            &path,
            vec![cov_row("@a", "big", false), cov_row("@b", "big", true)],
        ));
        let before = read_coverage_read_only(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            assert!(
                user_version(&conn) >= 4,
                "the old binary's migrate returns here"
            );
            conn.execute(
                "INSERT INTO backup_runs (timestamp, success, mode, snaps_created, snaps_sent,
                     bytes_sent, duration_secs, errors)
                 VALUES (1, 1, 'incremental', 2, 2, 0, 3, '')",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 DROP TRIGGER IF EXISTS files_ai; DROP TRIGGER IF EXISTS files_ad;
                 DROP TRIGGER IF EXISTS files_au; DROP TABLE IF EXISTS files_fts;
                 DROP TABLE IF EXISTS spans; DROP TABLE IF EXISTS files;
                 DROP TABLE IF EXISTS snapshots; PRAGMA foreign_keys = ON;",
            )
            .unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.pragma_update(None, "user_version", 4i64).unwrap();
        }
        assert_eq!(read_coverage_read_only(&path).unwrap(), before);
        let db = Database::open(&path).unwrap();
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(db.coverage_baseline().unwrap(), before);
        assert_eq!(run_rows(&db.conn).len(), 1);
    }

    /// A schema-6 database has no `subvol_uuid` column. Read read-only it is
    /// never migrated and every row reads "no UUID"; opened for writing it
    /// gains the column once, keeps its rows as they were, and a later
    /// record stores UUIDs (bd DAS-Backup-Manager-sp78.5).
    #[test]
    fn a_v6_coverage_table_reads_no_uuids_then_gains_the_column_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v6.db");
        let before = {
            let db = seeded(
                &path,
                vec![cov_row("@a", "big", false), cov_row("@b", "big", true)],
            );
            db.conn
                .execute_batch("ALTER TABLE coverage_baseline DROP COLUMN subvol_uuid;")
                .unwrap();
            db.conn.pragma_update(None, "user_version", 6i64).unwrap();
            db.coverage_baseline().unwrap()
        };
        // seeded rows carry no UUID, so the table as a schema-6 binary left
        // it reads the same.
        assert_eq!(read_coverage_read_only(&path).unwrap(), before);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(user_version(&conn), 6, "a read-only read migrates nothing");
        drop(conn);

        let db = Database::open(&path).unwrap();
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(db.coverage_baseline().unwrap(), before, "rows as they were");
        let uuid = "5eed0001-0000-4000-8000-000000000001";
        db.record_coverage(|b| {
            let mut rows = b.unwrap().rows;
            rows[0].subvol_uuid = Some(uuid.into());
            ((), rows, state(3))
        })
        .unwrap();
        assert_eq!(
            db.coverage_baseline().unwrap().unwrap().rows[0].subvol_uuid,
            Some(uuid.into())
        );
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(db.conn.total_changes(), 0, "a second open writes nothing");
    }

    /// A schema-7 table has `subvol_uuid` but no `volume_uuid`: read
    /// read-only its rows read no volume UUID and keep their subvolume UUID;
    /// opened for writing it gains the column, once (bd
    /// DAS-Backup-Manager-sp78.6).
    #[test]
    fn a_v7_coverage_table_gains_the_volume_uuid_column_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v7.db");
        let uuid = "5eed0001-0000-4000-8000-000000000001";
        let before = {
            let db = seeded(
                &path,
                vec![CoverageRow {
                    subvol_uuid: Some(uuid.into()),
                    ..cov_row("@a", "big", false)
                }],
            );
            db.conn
                .execute_batch("ALTER TABLE coverage_baseline DROP COLUMN volume_uuid;")
                .unwrap();
            db.conn.pragma_update(None, "user_version", 7i64).unwrap();
            db.coverage_baseline().unwrap().unwrap()
        };
        assert_eq!(before.rows[0].subvol_uuid.as_deref(), Some(uuid));
        assert_eq!(before.rows[0].volume_uuid, None);
        assert_eq!(
            read_coverage_read_only(&path).unwrap().unwrap(),
            before,
            "read-only: the missing column reads as no UUID"
        );
        assert_eq!(user_version(&Connection::open(&path).unwrap()), 7);

        let db = Database::open(&path).unwrap();
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
        assert_eq!(db.coverage_baseline().unwrap().unwrap(), before);
        db.record_coverage(|b| {
            let mut rows = b.unwrap().rows;
            rows[0].volume_uuid = Some("5eed1001-0000-4000-8000-000000001001".into());
            ((), rows, state(3))
        })
        .unwrap();
        assert_eq!(
            db.coverage_baseline().unwrap().unwrap().rows[0]
                .volume_uuid
                .as_deref(),
            Some("5eed1001-0000-4000-8000-000000001001")
        );
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(db.conn.total_changes(), 0, "a second open writes nothing");
    }

    #[test]
    fn rebuilding_the_content_tables_keeps_the_coverage_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let db = seeded(
            &path,
            vec![cov_row("@a", "big", false), cov_row("@b", "big", true)],
        );
        db.accept_coverage(None, Some("@b"), None, "T").unwrap();
        let (baseline, accepted) = (
            db.coverage_baseline().unwrap(),
            db.coverage_accepted().unwrap(),
        );
        assert_eq!(accepted.len(), 1);
        db.rebuild_content_tables().unwrap();
        assert_eq!(db.coverage_baseline().unwrap(), baseline);
        assert_eq!(db.coverage_accepted().unwrap(), accepted);
        assert_eq!(user_version(&db.conn), SCHEMA_VERSION);
    }

    #[test]
    fn a_recorded_check_replaces_the_baseline_and_a_failed_one_changes_nothing() {
        let db = Database::open(":memory:").unwrap();
        let got = db
            .record_coverage(|b| {
                assert_eq!(b, None);
                ("first", vec![cov_row("@a", "big", false)], state(1))
            })
            .unwrap();
        assert_eq!(got, "first");
        db.record_coverage(|b| {
            assert_eq!(b.unwrap().rows.len(), 1);
            (
                (),
                vec![cov_row("@b", "big", true), cov_row("@c", "big", false)],
                state(2),
            )
        })
        .unwrap();
        let b = db.coverage_baseline().unwrap().unwrap();
        assert_eq!(b.state, state(2));
        assert_eq!(
            b.rows,
            vec![cov_row("@b", "big", true), cov_row("@c", "big", false)]
        );

        db.conn
            .execute_batch(
                "CREATE TRIGGER no_state BEFORE INSERT ON coverage_state
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let err = db
            .record_coverage(|_| ((), vec![cov_row("@z", "big", false)], state(3)))
            .unwrap_err();
        assert!(err.contains("injected"), "{err}");
        assert_eq!(db.coverage_baseline().unwrap().unwrap(), b, "rolled back");
    }

    #[test]
    fn accept_takes_dropped_pairs_only_narrowed_by_each_filter() {
        let db = Database::open(":memory:").unwrap();
        db.record_coverage(|_| {
            (
                (),
                vec![
                    cov_row("@a", "big", false),
                    cov_row("@b", "big", true),
                    cov_row("@b", "small", true),
                    cov_row("@c", "small", true),
                ],
                state(2),
            )
        })
        .unwrap();
        // A covered pair is never accepted.
        assert!(
            db.accept_coverage(Some("/ssd"), Some("@a"), None, "T")
                .unwrap()
                .is_empty()
        );
        assert!(
            db.accept_coverage(Some("/other"), None, None, "T")
                .unwrap()
                .is_empty()
        );
        assert_eq!(db.coverage_baseline().unwrap().unwrap().rows.len(), 4);
        // --target narrows.
        let one = db
            .accept_coverage(Some("/ssd"), Some("@b"), Some("small"), "T1")
            .unwrap();
        assert_eq!(
            one,
            vec![AcceptedCoverage {
                volume: "/ssd".into(),
                subvolume: "@b".into(),
                target: "small".into(),
                drop_rule: "excluded".into(),
                dropped_since: "2026-10-02".into(),
                accepted_at: "T1".into(),
            }]
        );
        let left: Vec<(String, String)> = db
            .coverage_baseline()
            .unwrap()
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.subvolume, r.target))
            .collect();
        assert_eq!(
            left,
            [("@a", "big"), ("@b", "big"), ("@c", "small")]
                .map(|(s, t)| (s.to_string(), t.to_string()))
        );
        // --all takes every dropped pair, and leaves the covered one.
        let all = db.accept_coverage(None, None, None, "T2").unwrap();
        assert_eq!(all.len(), 2);
        let rows = db.coverage_baseline().unwrap().unwrap().rows;
        assert_eq!(rows, vec![cov_row("@a", "big", false)]);
        assert_eq!(db.coverage_accepted().unwrap().len(), 3);
    }

    #[test]
    fn an_accept_that_fails_part_way_accepts_nothing() {
        let db = Database::open(":memory:").unwrap();
        db.record_coverage(|_| {
            (
                (),
                vec![cov_row("@b", "big", true), cov_row("@c", "big", true)],
                state(2),
            )
        })
        .unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER second_fails BEFORE INSERT ON coverage_accepted
                 WHEN new.subvolume = '@c' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let err = db.accept_coverage(None, None, None, "T").unwrap_err();
        assert!(err.contains("injected"), "{err}");
        assert_eq!(db.coverage_baseline().unwrap().unwrap().rows.len(), 2);
        assert!(db.coverage_accepted().unwrap().is_empty());
    }

    #[test]
    fn the_baseline_refuses_a_half_dropped_row() {
        let db = Database::open(":memory:").unwrap();
        let insert = |since: Option<&str>, checks: i64, rule: Option<&str>| {
            db.conn.execute(
                "INSERT INTO coverage_baseline (volume, subvolume, target, source_label,
                     first_covered, last_covered, dropped_since, dropped_checks, drop_rule)
                 VALUES ('/v', ?1, 't', 's', 'd', 'd', ?2, ?3, ?4)",
                rusqlite::params![format!("{since:?}{checks}{rule:?}"), since, checks, rule],
            )
        };
        assert!(insert(Some("d"), 1, None).is_err(), "dropped with no rule");
        assert!(
            insert(None, 1, None).is_err(),
            "covered with a dropped count"
        );
        assert!(
            insert(Some("d"), 0, Some("r")).is_err(),
            "dropped, counted in no check"
        );
        assert!(insert(None, -1, None).is_err(), "a negative count");
        assert!(insert(None, 0, Some("r")).is_err(), "covered with a rule");
        assert!(insert(None, 0, None).is_ok());
        assert!(insert(Some("d"), 1, Some("r")).is_ok());
        assert!(
            db.conn
                .execute("INSERT INTO coverage_state VALUES (2, 'a', 'b', 1)", [])
                .is_err(),
            "one state row only"
        );
        assert!(
            db.conn
                .execute("INSERT INTO coverage_state VALUES (1, 'a', 'b', 0)", [])
                .is_err(),
            "a recorded state counts at least one check"
        );
    }

    #[test]
    fn reading_the_baseline_read_only_never_creates_or_migrates_anything() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");
        assert_eq!(read_coverage_read_only(&missing).unwrap(), None);
        assert!(read_accepted_read_only(&missing).unwrap().is_empty());
        assert!(!missing.exists());

        // A v4 database: no coverage tables, and it stays v4.
        let v4 = dir.path().join("v4.db");
        v3_fixture(
            &v4,
            &v3_runs(),
            "DROP TABLE coverage_state; DROP TABLE coverage_baseline; DROP TABLE coverage_accepted;",
        );
        Connection::open(&v4)
            .unwrap()
            .pragma_update(None, "user_version", 4i64)
            .unwrap();
        assert_eq!(read_coverage_read_only(&v4).unwrap(), None);
        assert!(read_accepted_read_only(&v4).unwrap().is_empty());
        assert_eq!(user_version(&Connection::open(&v4).unwrap()), 4);

        // Schema 5 with no check recorded.
        let empty = dir.path().join("empty.db");
        drop(Database::open(&empty).unwrap());
        assert_eq!(read_coverage_read_only(&empty).unwrap(), None);

        // One recorded.
        let full = dir.path().join("full.db");
        drop(seeded(&full, vec![cov_row("@a", "big", false)]));
        let b = read_coverage_read_only(&full).unwrap().unwrap();
        assert_eq!(
            (b.state, b.rows),
            (state(2), vec![cov_row("@a", "big", false)])
        );

        // Not a database: an error, never "no record".
        let garbage = dir.path().join("garbage.db");
        std::fs::write(&garbage, vec![0x5au8; 8192]).unwrap();
        let err = read_coverage_read_only(&garbage).unwrap_err();
        assert!(err.contains("garbage.db"), "{err}");
        assert!(read_accepted_read_only(&garbage).is_err());
        assert!(read_coverage_read_only(dir.path()).is_err(), "a directory");
    }

    #[test]
    fn a_stored_count_that_is_not_a_u32_is_an_error() {
        let db = Database::open(":memory:").unwrap();
        db.conn
            .execute(
                "INSERT INTO coverage_state VALUES (1, 'a', 'b', 4294967296)",
                [],
            )
            .unwrap();
        assert!(db.coverage_baseline().is_err());
    }
}
