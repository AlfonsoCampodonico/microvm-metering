use std::path::Path;

use mvmeter_core::UsageInterval;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::{Error, Result};

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS intervals (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    interval_id TEXT    NOT NULL UNIQUE,
    sandbox_id  TEXT    NOT NULL,
    node        TEXT    NOT NULL,
    runtime     TEXT    NOT NULL,
    state       TEXT    NOT NULL,
    start_ms    INTEGER NOT NULL,
    end_ms      INTEGER NOT NULL,
    tenant      TEXT,
    session     TEXT,
    task        TEXT,
    body        TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS intervals_end_ms ON intervals (end_ms);
CREATE INDEX IF NOT EXISTS intervals_sandbox ON intervals (sandbox_id, start_ms);
CREATE INDEX IF NOT EXISTS intervals_session ON intervals (session);
";

/// SQLite interval ledger.
///
/// `body` holds the interval exactly as the JSON-lines ledger would, so new
/// fields need no migration; the other columns exist to be queried.
/// `seq` only grows (AUTOINCREMENT), which is what [`SqliteLedger::read_after`]
/// relies on.
pub struct SqliteLedger {
    conn: Connection,
}

impl SqliteLedger {
    /// Open or create a ledger for writing.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// Open a ledger that must already exist (readers should not create one
    /// by mistyping a path).
    pub fn open_existing(path: &Path) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        Self::init(conn)
    }

    /// In-memory ledger, for tests.
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // WAL lets readers run while the agent appends. NORMAL sync is
        // durable across process crashes; a power cut can lose the last
        // few commits, same as an unsynced JSONL append.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(Error::Schema(format!(
                "ledger schema v{version} is newer than this build (v{SCHEMA_VERSION})"
            )));
        }
        conn.execute_batch(SCHEMA)?;
        if version < SCHEMA_VERSION {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(Self { conn })
    }

    /// Append one interval. Returns false if an interval with the same ID
    /// is already stored (re-imports and replays are no-ops).
    pub fn append(&mut self, i: &UsageInterval) -> Result<bool> {
        insert(&self.conn, i)
    }

    /// Append many intervals in one transaction. Returns how many were new.
    pub fn append_all<'a>(
        &mut self,
        intervals: impl IntoIterator<Item = &'a UsageInterval>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut added = 0;
        for i in intervals {
            added += insert(&tx, i)? as usize;
        }
        tx.commit()?;
        Ok(added)
    }

    /// Every interval that ended at or after `cutoff_ms`, in insert order.
    pub fn read(&self, cutoff_ms: u64) -> Result<Vec<UsageInterval>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT body FROM intervals WHERE end_ms >= ?1 ORDER BY seq")?;
        let rows = stmt.query_map([to_i64(cutoff_ms)], |r| r.get::<_, String>(0))?;
        rows.map(|b| Ok(serde_json::from_str(&b?)?)).collect()
    }

    /// Intervals inserted after `seq`, and the highest `seq` in the ledger
    /// (`after` itself if nothing is newer, lower if the file was replaced).
    pub fn read_after(&self, seq: i64) -> Result<(Vec<UsageInterval>, i64)> {
        let max: i64 =
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM intervals", [], |r| {
                    r.get(0)
                })?;
        if max <= seq {
            return Ok((Vec::new(), max));
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT body FROM intervals WHERE seq > ?1 AND seq <= ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map([seq, max], |r| r.get::<_, String>(0))?;
        let out = rows
            .map(|b| Ok(serde_json::from_str(&b?)?))
            .collect::<Result<Vec<_>>>()?;
        Ok((out, max))
    }

    /// Number of stored intervals.
    pub fn len(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM intervals", [], |r| r.get::<_, i64>(0))?
            as u64)
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Look one interval up by ID.
    pub fn get(&self, interval_id: &str) -> Result<Option<UsageInterval>> {
        let body: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM intervals WHERE interval_id = ?1",
                [interval_id],
                |r| r.get(0),
            )
            .optional()?;
        body.map(|b| Ok(serde_json::from_str(&b)?)).transpose()
    }
}

fn insert(conn: &Connection, i: &UsageInterval) -> Result<bool> {
    let body = serde_json::to_string(i)?;
    let state = serde_json::to_value(i.state)?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO intervals
         (interval_id, sandbox_id, node, runtime, state, start_ms, end_ms,
          tenant, session, task, body)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    let n = stmt.execute(params![
        i.interval_id,
        i.sandbox_id,
        i.node,
        i.runtime,
        state.as_str().unwrap_or_default(),
        to_i64(i.start_ms),
        to_i64(i.end_ms),
        i.identity.tenant,
        i.identity.session,
        i.identity.task,
        body,
    ])?;
    Ok(n == 1)
}

fn to_i64(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}
