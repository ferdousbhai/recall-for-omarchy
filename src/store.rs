//! The on-disk index: one SQLite file with files, their segments (with fp16 vectors), and an FTS5 table.
//!
//! Vectors live in the same database as everything else, so a crash can never leave them out of step with the rows
//! that describe them. At this scale (~20k vectors, ~30 MB) brute-force search over an in-memory copy takes a few
//! milliseconds; no vector database needed.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::bail;
use crate::error::Result;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::crawler::Candidate;
use crate::folders;
use crate::model::{FileKind, Modality, SegmentKind};
use crate::paths;
use crate::text;
use crate::vectors;

/// The main index's file in the index folder.
pub const MAIN_FILE: &str = "index.sqlite";
/// The code index is a file of its own beside it: code search never moves the rest (its meaning scale, its keyword
/// results, the vectors search keeps in memory), and turning it off deletes one file.
pub const CODE_FILE: &str = "code.sqlite";
pub const SCHEMA_VERSION: i64 = 5;

/// Additive change-log table + triggers tracking vector segment inserts, updates, and deletes (including cascaded
/// file deletions) so `Searcher` can update its in-memory vector matrix incrementally without a `SCHEMA_VERSION` bump.
const VECTOR_CHANGES_DDL: &str = "
CREATE TABLE IF NOT EXISTS vector_changes(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    segment_id INTEGER NOT NULL,
    op INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS segments_vec_ai AFTER INSERT ON segments WHEN NEW.vec IS NOT NULL BEGIN
    INSERT INTO vector_changes(segment_id, op) VALUES(NEW.id, 1);
END;
CREATE TRIGGER IF NOT EXISTS segments_vec_ad AFTER DELETE ON segments WHEN OLD.vec IS NOT NULL BEGIN
    INSERT INTO vector_changes(segment_id, op) VALUES(OLD.id, 0);
END;
CREATE TRIGGER IF NOT EXISTS segments_vec_au AFTER UPDATE OF vec, file, modality, kind, loc ON segments
WHEN OLD.vec IS NOT NULL OR NEW.vec IS NOT NULL BEGIN
    INSERT INTO vector_changes(segment_id, op) VALUES(OLD.id, 0);
    INSERT INTO vector_changes(segment_id, op) VALUES(NEW.id, CASE WHEN NEW.vec IS NOT NULL THEN 1 ELSE 0 END);
END;
CREATE TRIGGER IF NOT EXISTS files_vec_bd BEFORE DELETE ON files BEGIN
    INSERT INTO vector_changes(segment_id, op)
    SELECT id, 0 FROM segments WHERE file = OLD.id AND vec IS NOT NULL;
END;";

const MAX_VECTOR_CHANGES: i64 = 8_192;
const KEEP_VECTOR_CHANGES: i64 = 2_048;

/// Outcome of opening an index database in read-only WAL mode without creating or migrating it.
pub enum ReadOpen {
    /// Database exists at `SCHEMA_VERSION` and is ready for concurrent read-only queries.
    Ready(Store),
    /// Database file does not exist yet (index is empty).
    Missing,
    /// Database exists at an older schema version and must be migrated by a read-write opener first.
    NeedsMigration,
}

/// Keyword search's tokenizer. Marks (M*) count as letters, so Bengali vowel signs and Arabic harakat stay inside
/// their words: by default SQLite splits on them ("কলকাতায়" became "কলক", "ত", "য").
const TOKENIZER: &str = "porter unicode61 remove_diacritics 2 categories 'L* N* Co M*'";

/// A file as the index knows it.
#[derive(Clone, Debug)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub kind: FileKind,
    pub size: i64,
    pub mtime: f64,
    pub inode: u64,
    pub device: u64,
    pub state: String,
}

pub type Info = BTreeMap<String, String>;

pub struct Store {
    pub directory: PathBuf,
    pub file: PathBuf,
    pub db: Connection,
    /// When set, `pending`, `pending_count` and `counts` see only files under these folders: the app's helper sets the
    /// folders that are connected right now, so files on an unplugged drive neither fail nor count as waiting.
    scope: Option<Vec<String>>,
}

const FILE_COLUMNS: &str = "id, path, kind, size, mtime, inode, device, state";

fn record(row: &rusqlite::Row) -> rusqlite::Result<FileRecord> {
    Ok(FileRecord {
        id: row.get(0)?,
        path: row.get(1)?,
        kind: FileKind::parse(&row.get::<_, String>(2)?).unwrap_or(FileKind::Doc),
        size: row.get(3)?,
        mtime: row.get(4)?,
        inode: row.get::<_, i64>(5)? as u64,
        device: row.get::<_, i64>(6)? as u64,
        state: row.get(7)?,
    })
}

/// "everything that starts with `root`/" as a range on the UNIQUE path index.
fn range(root: &str) -> (String, String) {
    let prefix = if root.ends_with('/') { root.to_string() } else { format!("{root}/") };
    let end = format!("{prefix}\u{10FFFF}");
    (prefix, end)
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs_f64()
}

fn retry_busy<T>(mut op: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match op() {
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(err.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

impl Store {
    pub fn open(directory: &Path, name: &str) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let file = directory.join(name);
        let db = Connection::open(&file)?;
        // The app and its helper can open a brand-new index at the same moment; SQLite can return SQLITE_BUSY
        // immediately while two connections race to transition a fresh file into WAL mode.
        db.busy_timeout(Duration::from_secs(60))?;
        retry_busy(|| {
            let mode: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                db.execute_batch("PRAGMA journal_mode = WAL;")?;
            }
            Ok(())
        })?;
        db.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
        let mut store = Self { directory: directory.to_path_buf(), file, db, scope: None };
        store.migrate()?;
        // Not part of the schema version: indexes made before these additive objects get them without starting over,
        // and an earlier Recall opening the index leaves them alone.
        let has_kept: bool = store
            .db
            .query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'kept'", [], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if !has_kept {
            retry_busy(|| {
                store.db.execute_batch(
                    "CREATE TABLE IF NOT EXISTS kept(
                        file INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                        digest BLOB NOT NULL,     -- SHA-256 of the passage as it was embedded
                        vec BLOB NOT NULL,        -- its vector, as in segments
                        PRIMARY KEY(file, digest)
                    ) WITHOUT ROWID;",
                )
            })?;
        }
        let has_segments_meta: bool = store
            .db
            .query_row("SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'segments_meta'", [], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if !has_segments_meta {
            retry_busy(|| {
                store.db.execute_batch(
                    "CREATE INDEX IF NOT EXISTS segments_meta ON segments(file, kind, modality);",
                )
            })?;
        }
        let vector_log_objects: i64 = store.db.query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE (type = 'table' AND name = 'vector_changes') \
                OR (type = 'trigger' AND name IN ('segments_vec_ai', 'segments_vec_ad', 'segments_vec_au', 'files_vec_bd'))",
            [],
            |row| row.get(0),
        )?;
        if vector_log_objects < 5 {
            retry_busy(|| store.db.execute_batch(VECTOR_CHANGES_DDL))?;
        }
        store.db.busy_timeout(Duration::from_secs(5))?;
        Ok(store)
    }

    /// Opens an existing index database strictly read-only (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`)
    /// so metadata/file-listing RPCs run concurrently against WAL snapshots without blocking behind indexer writes.
    pub fn open_readonly(directory: &Path, name: &str) -> Result<ReadOpen> {
        let file = directory.join(name);
        if !file.is_file() {
            return Ok(ReadOpen::Missing);
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = match Connection::open_with_flags(&file, flags) {
            Ok(db) => db,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::CannotOpen && !file.is_file() =>
            {
                return Ok(ReadOpen::Missing);
            }
            Err(err) => return Err(err.into()),
        };
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA query_only = ON;")?;
        let version: i64 = retry_busy(|| db.query_row("PRAGMA user_version", [], |row| row.get(0)))?;
        if version > SCHEMA_VERSION {
            bail!("this index was made by a newer Recall (schema {version})");
        }
        if version < SCHEMA_VERSION {
            return Ok(ReadOpen::NeedsMigration);
        }
        Ok(ReadOpen::Ready(Self {
            directory: directory.to_path_buf(),
            file,
            db,
            scope: None,
        }))
    }

    pub fn is_code(&self) -> bool {
        self.file.file_name().and_then(|n| n.to_str()) == Some(CODE_FILE)
    }

    /// Bytes on disk: the database and its write-ahead log.
    pub fn size_of(file: &Path) -> u64 {
        let wal = PathBuf::from(format!("{}-wal", file.display()));
        [file.to_path_buf(), wal].iter().filter_map(|path| path.metadata().ok()).map(|m| m.len()).sum()
    }

    fn migrate(&mut self) -> Result<()> {
        let version: i64 = retry_busy(|| self.db.query_row("PRAGMA user_version", [], |row| row.get(0)))?;
        if version > SCHEMA_VERSION {
            bail!("this index was made by a newer Recall (schema {version})");
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        // The app and its helper can open the index at the same moment: one makes it while the other waits.
        retry_busy(|| {
            let tx = self.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if version < SCHEMA_VERSION {
                // Older layouts came before this engine: start over (the next sync reads everything again).
                tx.execute_batch(
                    "DROP TRIGGER IF EXISTS files_vec_bd; DROP TRIGGER IF EXISTS segments_vec_au; \
                     DROP TRIGGER IF EXISTS segments_vec_ad; DROP TRIGGER IF EXISTS segments_vec_ai; \
                     DROP TABLE IF EXISTS vector_changes; \
                     DROP TABLE IF EXISTS kept; DROP TABLE IF EXISTS fts; DROP TABLE IF EXISTS segments; \
                     DROP TABLE IF EXISTS files; \
                     DROP TABLE IF EXISTS meta;",
                )?;
                tx.execute_batch(&format!(
                    "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                    CREATE TABLE files(
                        id INTEGER PRIMARY KEY,
                        path TEXT NOT NULL UNIQUE,
                        kind TEXT NOT NULL,
                        size INTEGER NOT NULL,
                        mtime REAL NOT NULL,
                        inode INTEGER NOT NULL,
                        device INTEGER NOT NULL,
                        state TEXT NOT NULL DEFAULT 'pending',   -- pending | done | partial | skipped | failed
                        detail TEXT,                              -- why skipped/failed, or how far a long file has been read
                        info TEXT,                                -- JSON: pixels, pages, duration, date taken, read_to/read_end
                        indexed_at REAL
                    );
                    CREATE INDEX files_inode ON files(device, inode);
                    CREATE INDEX files_state ON files(state, kind);
                    CREATE TABLE segments(
                        id INTEGER PRIMARY KEY,
                        file INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                        kind TEXT NOT NULL,       -- SegmentKind
                        modality TEXT NOT NULL,   -- the vector's Modality ('none' without one)
                        loc REAL,                 -- PDF page, chunk, start second, or first line or cell
                        loc_end REAL,
                        excerpt TEXT,
                        vec BLOB                  -- 768 × float16, L2-normalized
                    );
                    CREATE INDEX segments_file ON segments(file);
                    CREATE INDEX segments_meta ON segments(file, kind, modality);
                    CREATE VIRTUAL TABLE fts USING fts5(name, body, original UNINDEXED, tokenize = \"{TOKENIZER}\");
                    CREATE TABLE kept(
                        file INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                        digest BLOB NOT NULL,
                        vec BLOB NOT NULL,
                        PRIMARY KEY(file, digest)
                    ) WITHOUT ROWID;
                    {VECTOR_CHANGES_DDL}
                    PRAGMA user_version = {SCHEMA_VERSION};"
                ))?;
            }
            tx.commit()
        })?;
        Ok(())
    }

    /// Runs `body` in one transaction (BEGIN IMMEDIATE), rolled back if it fails.
    pub fn transaction<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        match body() {
            Ok(value) => {
                self.db.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(error) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn set_scope(&mut self, scope: Option<Vec<String>>) {
        self.scope = scope;
    }

    /// The scope as SQL and its values.
    fn scope_sql(&self) -> (String, Vec<Value>) {
        match &self.scope {
            None => (String::new(), Vec::new()),
            Some(roots) if roots.is_empty() => (" AND 0".into(), Vec::new()),
            Some(roots) => {
                let sql = roots.iter().map(|_| "(path >= ? AND path < ?)").collect::<Vec<_>>().join(" OR ");
                let values = roots.iter().flat_map(|root| {
                    let (from, to) = range(root);
                    [Value::Text(from), Value::Text(to)]
                });
                (format!(" AND ({sql})"), values.collect())
            }
        }
    }

    // MARK: Meta

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self.db.prepare_cached("SELECT value FROM meta WHERE key = ?")?;
        Ok(stmt.query_row([key], |row| row.get(0)).optional()?)
    }

    pub fn set_meta(&self, key: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(value) => self.db.prepare_cached(
                "INSERT INTO meta(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?.execute([key, value])?,
            None => self.db.prepare_cached("DELETE FROM meta WHERE key = ?")?.execute([key])?,
        };
        Ok(())
    }

    // MARK: Files

    /// Every file under one of `roots`.
    pub fn files_under(&self, roots: &[String]) -> Result<Vec<FileRecord>> {
        let mut out = Vec::new();
        let mut statement = self.db.prepare_cached(&format!("SELECT {FILE_COLUMNS} FROM files WHERE path >= ? AND path < ?"))?;
        let mut seen = HashSet::new();
        // A folder inside another one listed is already covered, and identical roots are queried once.
        for root in roots.iter().filter(|root| !roots.iter().any(|other| folders::is_inside(root, other))) {
            let (from, to) = range(root);
            if !seen.insert(from.clone()) {
                continue;
            }
            for file in statement.query_map([from, to], record)? {
                out.push(file?);
            }
        }
        Ok(out)
    }

    /// Counts of files under `root`, grouped by `(kind, state)`.
    pub fn root_summary_counts(&self, root: &str) -> Result<Vec<(String, String, usize)>> {
        let (from, to) = range(root);
        let mut statement = self.db.prepare_cached(
            "SELECT kind, state, COUNT(*) FROM files WHERE path >= ? AND path < ? GROUP BY kind, state",
        )?;
        let rows = statement.query_map([from, to], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)? as usize))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds a file (pending) and returns its id.
    pub fn insert(&self, file: &Candidate) -> Result<i64> {
        self.db.prepare_cached(
            "INSERT INTO files(path, kind, size, mtime, inode, device) VALUES(?, ?, ?, ?, ?, ?)",
        )?.execute(params![file.path, file.kind.as_str(), file.size, file.mtime, file.inode as i64, file.device as i64])?;
        let id = self.db.last_insert_rowid();
        self.add_name_row(id, &file.path)?;
        Ok(id)
    }

    /// The file changed on disk: drop what was extracted from it and queue it again. The vectors of its passages are
    /// kept aside (see `kept`), so the ones it still has when it's read again aren't embedded twice.
    pub fn requeue_as(&self, id: i64, file: &Candidate) -> Result<()> {
        self.keep_vectors(id)?;
        self.delete_segments(id, true)?;
        self.db
            .prepare_cached(
                "UPDATE files SET kind = ?, size = ?, mtime = ?, inode = ?, device = ?, state = 'pending', \
                 detail = NULL, info = NULL, indexed_at = NULL WHERE id = ?",
            )?
            .execute(params![file.kind.as_str(), file.size, file.mtime, file.inode as i64, file.device as i64, id])?;
        Ok(())
    }

    /// Sets aside the vectors of a file's chunks and code stretches, each under the digest of its text. A file that
    /// changes again before it's read keeps what was set aside the first time.
    fn keep_vectors(&self, id: i64) -> Result<()> {
        let mut read = self.db.prepare_cached(
            "SELECT coalesce(fts.original, fts.body), s.vec FROM segments s JOIN fts ON fts.rowid = s.id \
             WHERE s.file = ? AND s.kind IN ('chunk', 'lines', 'cells') AND s.vec IS NOT NULL",
        )?;
        let mut write = self.db.prepare_cached("INSERT OR IGNORE INTO kept(file, digest, vec) VALUES(?, ?, ?)")?;
        let rows = read.query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)))?;
        for row in rows {
            let (text, vector) = row?;
            write.execute(params![id, digest(&text).as_slice(), vector])?;
        }
        Ok(())
    }

    /// The vectors set aside when a file changed, by the digest of the text each was made from: a chat or a log that
    /// grew has all its earlier chunks here, and only its new end goes to the model. They are this index's own
    /// vectors (`reset_all` drops them with the rest), and they go once the file has been read (`finish`).
    pub fn kept(&self, id: i64) -> Result<HashMap<[u8; 32], Vec<f32>>> {
        let mut statement = self.db.prepare_cached("SELECT digest, vec FROM kept WHERE file = ?")?;
        let rows = statement.query_map([id], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (key, blob) = row?;
            let Ok(key) = <[u8; 32]>::try_from(key.as_slice()) else { continue };
            out.insert(key, vectors::from_half(&blob));
        }
        Ok(out)
    }

    /// Same inode, size and date at a new path: a move or rename. Only the path changes; nothing is re-embedded.
    pub fn move_to(&self, id: i64, path: &str) -> Result<()> {
        self.db.prepare_cached("UPDATE files SET path = ? WHERE id = ?")?.execute(params![path, id])?;
        let name = name_text(path);
        let folder = folder_text(path);
        self.db.prepare_cached(
            "UPDATE fts SET name = ?, body = ? WHERE rowid IN (SELECT id FROM segments WHERE file = ? AND kind = 'name')",
        )?.execute(params![text::normalized_cow(&name).as_ref(), text::normalized_cow(&folder).as_ref(), id])?;
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.db.prepare_cached("DELETE FROM fts WHERE rowid IN (SELECT id FROM segments WHERE file = ?)")?.execute([id])?;
        self.db.prepare_cached("DELETE FROM files WHERE id = ?")?.execute([id])?;
        Ok(())
    }

    /// Removes every file that isn't under one of `roots` (folders taken out of the app). Returns how many went.
    pub fn prune(&self, roots: &[String]) -> Result<usize> {
        let prefixes: Vec<String> =
            roots.iter().map(|root| if root.ends_with('/') { root.clone() } else { format!("{root}/") }).collect();
        let mut gone = Vec::new();
        {
            let mut statement = self.db.prepare("SELECT id, path FROM files")?;
            let rows = statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, path) = row?;
                if !prefixes.iter().any(|prefix| path.starts_with(prefix)) {
                    gone.push(id);
                }
            }
        }
        if !gone.is_empty() {
            self.transaction(|| {
                for id in &gone {
                    self.delete(*id)?;
                }
                Ok(())
            })?;
        }
        Ok(gone.len())
    }

    /// Queues every file again and forgets the fingerprint (after the model or settings changed).
    pub fn reset_all(&self) -> Result<()> {
        self.transaction(|| {
            self.db.execute("DELETE FROM fts WHERE rowid IN (SELECT id FROM segments WHERE kind != 'name')", [])?;
            self.db.execute("DELETE FROM segments WHERE kind != 'name'", [])?;
            self.db.execute("DELETE FROM kept", [])?; // another model's vectors
            self.db.execute("UPDATE files SET state = 'pending', detail = NULL, info = NULL, indexed_at = NULL", [])?;
            self.set_meta("fingerprint", None)?;
            self.advance_vector_log_floor_and_clear()
        })
    }

    fn advance_vector_log_floor_and_clear(&self) -> Result<()> {
        let max_seq: i64 = self
            .db
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM vector_changes")?
            .query_row([], |row| row.get(0))?;
        let current_floor: i64 = self
            .meta("vector_log_floor")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let current_epoch: i64 = self
            .meta("vector_reset_epoch")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let next_floor = max_seq.max(current_floor);
        let next_epoch = current_epoch.saturating_add(1);
        self.db.execute("DELETE FROM vector_changes", [])?;
        self.set_meta("vector_log_floor", Some(&next_floor.to_string()))?;
        self.set_meta("vector_reset_epoch", Some(&next_epoch.to_string()))
    }

    /// Trims old `vector_changes` entries once the log exceeds `MAX_VECTOR_CHANGES`, retaining the latest
    /// `KEEP_VECTOR_CHANGES` entries for incremental readers and advancing `vector_log_floor` so older readers
    /// cleanly fall back to a full reload.
    pub fn prune_vector_changes(&self) -> Result<()> {
        let count: i64 = self
            .db
            .prepare_cached("SELECT COUNT(*) FROM vector_changes")?
            .query_row([], |row| row.get(0))?;
        if count <= MAX_VECTOR_CHANGES {
            return Ok(());
        }
        let cutoff: Option<i64> = self
            .db
            .prepare_cached("SELECT seq FROM vector_changes ORDER BY seq DESC LIMIT 1 OFFSET ?")?
            .query_row([KEEP_VECTOR_CHANGES], |row| row.get(0))
            .optional()?;
        let Some(cutoff) = cutoff else {
            return Ok(());
        };
        self.transaction(|| {
            let current_floor: i64 = self
                .meta("vector_log_floor")?
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            self.db
                .prepare_cached("DELETE FROM vector_changes WHERE seq <= ?")?
                .execute([cutoff])?;
            let floor = current_floor.max(cutoff);
            self.set_meta("vector_log_floor", Some(&floor.to_string()))
        })
    }

    /// Queues the failed files again once the tools that read them have changed (`tools`: `tools::fingerprint()`),
    /// and returns how many. A failure is otherwise final until the file itself changes.
    pub fn retry_failed(&self, tools: &str) -> Result<usize> {
        if self.meta("tools")?.as_deref() == Some(tools) {
            return Ok(0);
        }
        self.transaction(|| {
            self.db.execute(
                "DELETE FROM fts WHERE rowid IN (SELECT s.id FROM segments s JOIN files f ON f.id = s.file \
                 WHERE f.state = 'failed' AND s.kind != 'name')",
                [],
            )?;
            self.db.execute(
                "DELETE FROM segments WHERE kind != 'name' AND file IN (SELECT id FROM files WHERE state = 'failed')",
                [],
            )?;
            let retried = self.db.execute(
                "UPDATE files SET state = 'pending', detail = NULL, info = NULL, indexed_at = NULL WHERE state = 'failed'",
                [],
            )?;
            self.set_meta("tools", Some(tools))?;
            Ok(retried)
        })
    }

    /// Files waiting to be embedded, in indexing order; `only` narrows it to some files (just-added ones).
    pub fn pending(&self, limit: Option<usize>, only: Option<&[i64]>) -> Result<Vec<FileRecord>> {
        if only.is_some_and(|ids| ids.is_empty()) {
            return Ok(Vec::new());
        }
        let filter = only
            .map(|ids| format!(" AND id IN ({})", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")))
            .unwrap_or_default();
        let (scope, mut values) = self.scope_sql();
        values.push(Value::Integer(limit.map(|n| n as i64).unwrap_or(-1)));
        let sql = format!(
            "SELECT {FILE_COLUMNS} FROM files WHERE state = 'pending'{filter}{scope} ORDER BY {}, mtime DESC LIMIT ?",
            FileKind::INDEXING_ORDER_SQL
        );
        let mut statement = self.db.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values.iter()), record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn pending_count(&self) -> Result<usize> {
        let (scope, values) = self.scope_sql();
        let sql = format!("SELECT COUNT(*) FROM files WHERE state = 'pending'{scope}");
        Ok(self.db.query_row(&sql, params_from_iter(values.iter()), |row| row.get::<_, i64>(0))? as usize)
    }

    /// Long files with pages or chunks still to read after their first step, in indexing order.
    pub fn unfinished(&self) -> Result<Vec<FileRecord>> {
        let (scope, values) = self.scope_sql();
        let sql = format!(
            "SELECT {FILE_COLUMNS} FROM files WHERE state = 'partial'{scope} ORDER BY {}, mtime DESC",
            FileKind::INDEXING_ORDER_SQL
        );
        let mut statement = self.db.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values.iter()), record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many long files are unfinished, and how many of their pages and chunks are left to read.
    pub fn unfinished_count(&self) -> Result<(usize, usize)> {
        let (scope, values) = self.scope_sql();
        let sql = format!(
            "SELECT COUNT(*), SUM(MAX(0, CAST(json_extract(info, '$.read_end') AS INTEGER) \
             - CAST(json_extract(info, '$.read_to') AS INTEGER))) FROM files WHERE state = 'partial'{scope}"
        );
        let (files, left): (i64, Option<i64>) =
            self.db.query_row(&sql, params_from_iter(values.iter()), |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok((files as usize, left.unwrap_or(0) as usize))
    }

    /// What indexing learned about a file (`finish`'s `info`).
    pub fn info(&self, id: i64) -> Result<Info> {
        let json: Option<String> =
            self.db.query_row("SELECT info FROM files WHERE id = ?", [id], |row| row.get(0)).optional()?.flatten();
        Ok(json.and_then(|json| parse_info(&json)).unwrap_or_default())
    }

    /// The last page or chunk stored for a file (where a long file's reading got to, when its info doesn't say).
    pub fn last_place(&self, id: i64) -> Result<Option<usize>> {
        let last: Option<f64> = self.db.query_row(
            "SELECT MAX(loc) FROM segments WHERE file = ? AND kind IN ('page', 'page_image', 'chunk')",
            [id],
            |row| row.get(0),
        )?;
        Ok(last.map(|place| place as usize))
    }

    pub fn finish(&self, id: i64, state: &str, detail: Option<&str>, info: &Info) -> Result<()> {
        let json = if info.is_empty() { None } else { Some(serde_json::to_string(info)?) };
        self.db.prepare_cached(
            "UPDATE files SET state = ?, detail = ?, info = ?, indexed_at = ? WHERE id = ?",
        )?.execute(params![state, detail, json, now(), id])?;
        // A long file is read in steps and needs what was set aside until its last one.
        if state != "partial" {
            self.db.prepare_cached("DELETE FROM kept WHERE file = ?")?.execute([id])?;
        }
        Ok(())
    }

    // MARK: Segments

    /// Adds a segment; `text` goes into keyword search (normalized, see `text`), `vector` into meaning search.
    #[allow(clippy::too_many_arguments)]
    pub fn add_segment(&self, file: i64, kind: SegmentKind, modality: Modality, loc: Option<f64>,
                       loc_end: Option<f64>, excerpt: Option<&str>, text: Option<&str>, vector: Option<&[f32]>)
        -> Result<()> {
        let modality = if vector.is_some() { modality } else { Modality::None };
        let blob = vector.map(vectors::half);
        self.db.prepare_cached(
            "INSERT INTO segments(file, kind, modality, loc, loc_end, excerpt, vec) VALUES(?, ?, ?, ?, ?, ?, ?)",
        )?.execute(params![file, kind.as_str(), modality.as_str(), loc, loc_end, excerpt, blob])?;
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            let body = text::normalized_cow(text);
            let original = (body.as_ref() != text).then_some(text);
            self.db.prepare_cached(
                "INSERT INTO fts(rowid, name, body, original) VALUES(?, '', ?, ?)",
            )?.execute(params![self.db.last_insert_rowid(), body.as_ref(), original])?;
        }
        Ok(())
    }

    fn add_name_row(&self, file: i64, path: &str) -> Result<()> {
        self.db.prepare_cached("INSERT INTO segments(file, kind, modality) VALUES(?, 'name', 'none')")?.execute([file])?;
        let name = name_text(path);
        let folder = folder_text(path);
        self.db.prepare_cached("INSERT INTO fts(rowid, name, body) VALUES(?, ?, ?)")?.execute(params![
            self.db.last_insert_rowid(),
            text::normalized_cow(&name).as_ref(),
            text::normalized_cow(&folder).as_ref(),
        ])?;
        Ok(())
    }

    fn delete_segments(&self, file: i64, keeping_name: bool) -> Result<()> {
        if keeping_name {
            self.db
                .prepare_cached("DELETE FROM fts WHERE rowid IN (SELECT id FROM segments WHERE file = ? AND kind != 'name')")?
                .execute([file])?;
            self.db.prepare_cached("DELETE FROM segments WHERE file = ? AND kind != 'name'")?.execute([file])?;
        } else {
            self.db
                .prepare_cached("DELETE FROM fts WHERE rowid IN (SELECT id FROM segments WHERE file = ?)")?
                .execute([file])?;
            self.db.prepare_cached("DELETE FROM segments WHERE file = ?")?.execute([file])?;
        }
        Ok(())
    }

    // MARK: Stats

    pub fn counts(&self) -> Result<Counts> {
        let mut counts = Counts::default();
        let (scope, values) = self.scope_sql();
        {
            let sql = format!("SELECT kind, state, COUNT(*) FROM files WHERE 1{scope} GROUP BY kind, state");
            let mut statement = self.db.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(values.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
            })?;
            for row in rows {
                let (kind, state, count) = row?;
                counts.by_kind_and_state.entry(kind).or_default().insert(state, count as usize);
            }
        }
        (counts.unfinished, counts.left) = self.unfinished_count()?;
        let in_scope =
            if self.scope.is_none() { String::new() } else { format!(" AND file IN (SELECT id FROM files WHERE 1{scope})") };
        // `add_segment` stores `modality = 'none'` iff `vec IS NULL`, so counting via `modality` is answered straight
        // from the covering `segments_meta` index without touching 1.5 KB vector BLOB pages.
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN modality != 'none' THEN 1 ELSE 0 END), 0) \
             FROM segments WHERE kind != 'name'{in_scope}"
        );
        let (segments, vectors): (i64, i64) =
            self.db.query_row(&sql, params_from_iter(values.iter()), |row| Ok((row.get(0)?, row.get(1)?)))?;
        counts.segments = segments as usize;
        counts.vectors = vectors as usize;
        Ok(counts)
    }
}

#[derive(Default, Debug)]
pub struct Counts {
    pub by_kind_and_state: BTreeMap<String, BTreeMap<String, usize>>,
    pub vectors: usize,
    pub segments: usize,
    /// Long files still being read, and their pages and chunks left.
    pub unfinished: usize,
    pub left: usize,
}

/// What `kept` files a passage under: the SHA-256 of its text.
pub fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// `info` as stored: a JSON object of strings.
pub fn parse_info(json: &str) -> Option<Info> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let object = value.as_object()?;
    Some(
        object
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().map(String::from).unwrap_or_else(|| value.to_string())))
            .collect(),
    )
}

/// `body` and `original` for keyword search: the normalized text, and the text as written if that differs.
pub fn keyword_text(text: &str) -> (String, Option<String>) {
    let normalized = text::normalized(text);
    let original = (normalized != text).then(|| text.to_string());
    (normalized, original)
}

/// "Screenshot 2026-10-01 at 9.41.07.png" → searchable words.
pub fn name_text(path: &str) -> String {
    Path::new(path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The folders a file sits in, relative to the home folder ("Downloads Invoices"), as low-weight keywords.
pub fn folder_text(path: &str) -> String {
    let home = paths::home();
    let parent = folders::parent(path);
    let relative = Path::new(parent)
        .strip_prefix(&home)
        .map(|p| p.to_string_lossy())
        .unwrap_or(Cow::Borrowed(parent));
    relative.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_text_matches_home_by_path_component() {
        let home = paths::home().to_string_lossy().into_owned();
        let inside = format!("{home}/Downloads/Invoices/a.pdf");
        assert_eq!(folder_text(&inside), "Downloads Invoices");
        let sibling = format!("{home}2/notes/a.pdf");
        assert!(folder_text(&sibling).ends_with("2 notes"), "got {:?}", folder_text(&sibling));
        assert_ne!(folder_text(&sibling), "2 notes");
    }

    #[test]
    fn failed_files_are_queued_again_only_when_the_tools_change() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), MAIN_FILE).unwrap();
        let file = |path: &str, inode: u64| Candidate {
            path: path.into(),
            kind: FileKind::Video,
            size: 10,
            mtime: 1.0,
            inode,
            device: 1,
        };
        let failed = store.insert(&file("/r/clip.mp4", 1)).unwrap();
        let done = store.insert(&file("/r/film.mp4", 2)).unwrap();
        store.finish(failed, "failed", Some("unreadable"), &Info::new()).unwrap();
        store.finish(done, "done", None, &Info::new()).unwrap();
        assert_eq!(store.retry_failed("ffmpeg=1").unwrap(), 1);
        assert_eq!(store.pending(None, None).unwrap().iter().map(|f| f.id).collect::<Vec<_>>(), [failed]);
        store.finish(failed, "failed", Some("unreadable"), &Info::new()).unwrap();
        assert_eq!(store.retry_failed("ffmpeg=1").unwrap(), 0);
        assert_eq!(store.pending_count().unwrap(), 0);
        assert_eq!(store.retry_failed("ffmpeg=2").unwrap(), 1);
    }

    #[test]
    fn files_under_deduplicates_identical_roots_and_root_summary_counts_matches() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), MAIN_FILE).unwrap();
        let candidate = |path: &str, kind: FileKind, inode: u64| Candidate {
            path: path.into(),
            kind,
            size: 10,
            mtime: 1.0,
            inode,
            device: 1,
        };
        let a = store.insert(&candidate("/r/a.pdf", FileKind::Pdf, 1)).unwrap();
        let b = store.insert(&candidate("/r/b.txt", FileKind::Doc, 2)).unwrap();
        store.finish(a, "done", None, &Info::new()).unwrap();
        store.finish(b, "partial", None, &Info::new()).unwrap();
        let files = store.files_under(&["/r".into(), "/r".into(), "/r/".into()]).unwrap();
        assert_eq!(files.len(), 2);
        let mut counts = store.root_summary_counts("/r").unwrap();
        counts.sort();
        assert_eq!(counts, vec![("doc".into(), "partial".into(), 1), ("pdf".into(), "done".into(), 1)]);
    }

    #[test]
    fn concurrent_open_of_fresh_store_does_not_fail_with_database_locked() {
        let dir = crate::paths::tempdir().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = dir.path().to_path_buf();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    Store::open(&path, MAIN_FILE).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn counts_uses_covering_segments_meta_index_and_matches_vectors() {
        let dir = crate::paths::tempdir().unwrap();
        let mut store = Store::open(dir.path(), MAIN_FILE).unwrap();
        let a = store
            .insert(&Candidate { path: "/a/doc.txt".into(), kind: FileKind::Doc, size: 10, mtime: 1.0, inode: 1, device: 1 })
            .unwrap();
        let b = store
            .insert(&Candidate { path: "/b/pic.jpg".into(), kind: FileKind::Image, size: 10, mtime: 1.0, inode: 2, device: 1 })
            .unwrap();
        let vec = vec![0.1f32; vectors::DIMENSION];
        store.add_segment(a, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("hi"), Some(&vec)).unwrap();
        store.add_segment(a, SegmentKind::Ocr, Modality::Text, None, None, None, Some("ocr"), None).unwrap();
        store.add_segment(b, SegmentKind::Image, Modality::Image, None, None, None, None, Some(&vec)).unwrap();

        let all = store.counts().unwrap();
        assert_eq!(all.segments, 3);
        assert_eq!(all.vectors, 2);

        store.set_scope(Some(vec!["/a".into()]));
        let scoped = store.counts().unwrap();
        assert_eq!(scoped.segments, 2);
        assert_eq!(scoped.vectors, 1);

        let plan: String = store
            .db
            .query_row(
                "EXPLAIN QUERY PLAN SELECT COUNT(*), COALESCE(SUM(CASE WHEN modality != 'none' THEN 1 ELSE 0 END), 0) \
                 FROM segments WHERE kind != 'name'",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("COVERING INDEX segments_meta"), "unexpected query plan: {plan}");
    }
}
