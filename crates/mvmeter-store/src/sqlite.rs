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
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO meta (key, value) VALUES ('ledger_id', lower(hex(randomblob(16))));
";

/// One page of [`SqliteLedger::read_page`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    pub intervals: Vec<UsageInterval>,
    /// `seq` of the last interval in `intervals`: the cursor for the next page.
    pub next: i64,
    /// Highest `seq` in the ledger when the page was read.
    pub max: i64,
}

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

    /// Up to `limit` intervals inserted after `seq`, oldest first, with the
    /// `seq` of the last one returned (`seq` itself if none) and the highest
    /// `seq` in the ledger. Fetch again from the returned cursor until it
    /// reaches the maximum.
    pub fn read_page(&self, seq: i64, limit: u32) -> Result<Page> {
        let max: i64 =
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM intervals", [], |r| {
                    r.get(0)
                })?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, body FROM intervals WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![seq, limit], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut intervals = Vec::new();
        let mut next = seq;
        for row in rows {
            let (s, body) = row?;
            intervals.push(serde_json::from_str(&body)?);
            next = s;
        }
        Ok(Page {
            intervals,
            next,
            max,
        })
    }

    /// Every interval that overlaps `[from_ms, to_ms)`.
    pub fn read_overlapping(&self, from_ms: u64, to_ms: u64) -> Result<Vec<UsageInterval>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT body FROM intervals WHERE end_ms > ?1 AND start_ms < ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map([to_i64(from_ms), to_i64(to_ms)], |r| r.get::<_, String>(0))?;
        rows.map(|b| Ok(serde_json::from_str(&b?)?)).collect()
    }

    /// ID of the sandbox's first interval (earliest start, then earliest
    /// insert), the one `PriceModel::price_all` applies `minimum_secs` to.
    /// Lets a reader that sees only new rows price them as a full read would.
    pub fn first_interval_id(&self, sandbox_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT interval_id FROM intervals WHERE sandbox_id = ?1
                 ORDER BY start_ms, seq LIMIT 1",
                [sandbox_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// A random ID created with the ledger file. A replaced or recreated
    /// ledger gets a new one, so a reader that keeps a `seq` cursor knows
    /// to start over instead of skipping the new file's first rows.
    pub fn ledger_id(&self) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'ledger_id'", [], |r| {
                r.get(0)
            })?)
    }

    /// The underlying connection, for crates that keep their own tables
    /// next to the intervals (the fleet aggregator's cursors).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Mutable access to the connection, for transactions.
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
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

/// Insert one interval through `conn` (a connection or an open
/// transaction). Returns false if its `interval_id` is already stored.
pub fn insert(conn: &Connection, i: &UsageInterval) -> Result<bool> {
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
