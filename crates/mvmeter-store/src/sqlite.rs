use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use mvmeter_core::{FirstRun, UsageInterval};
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
    /// The cursor for the next page: `seq` of the last interval in
    /// `intervals`, or `max` once everything has been read.
    pub next: i64,
    /// Highest `seq` in the ledger when the page was read.
    pub max: i64,
}

/// SQLite interval ledger.
///
/// `body` holds the interval exactly as the JSON-lines ledger would, so new
/// fields need no migration; the other columns exist to be queried.
/// `seq` only grows (AUTOINCREMENT), which is what readers that keep a
/// cursor rely on.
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
        let max = self.max_seq()?;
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
    /// cursor for the next page and the highest `seq` in the ledger. Fetch again from the returned cursor until it
    /// reaches the maximum.
    pub fn read_page(&self, seq: i64, limit: u32) -> Result<Page> {
        let max = self.max_seq()?;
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
        if intervals.len() < limit as usize {
            // Everything up to `max` has been read; the last rows may have
            // been pruned, so `max` can lie past the last one returned.
            next = next.max(max);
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

    /// The highest `seq` ever given out. Unlike `MAX(seq)` it does not go
    /// back when rows are pruned.
    pub fn max_seq(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'intervals'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// The sandbox's first run, the one `PriceModel::price` applies
    /// `minimum_secs` to. Lets a reader that sees only some rows
    /// price them as a full read would.
    pub fn first_run(&self, sandbox_id: &str) -> Result<Option<FirstRun>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT body FROM intervals WHERE sandbox_id = ?1 AND state = 'running'
             ORDER BY start_ms, seq",
        )?;
        // Nearly always the first row; empty intervals before it are rare.
        let mut rows = stmt.query([sandbox_id])?;
        while let Some(r) = rows.next()? {
            let first = FirstRun::new(&serde_json::from_str(&r.get::<_, String>(0)?)?);
            if first.is_some() {
                return Ok(first);
            }
        }
        Ok(None)
    }

    /// See [`crate::each_sandbox`]. Everything is read from one snapshot of
    /// the ledger, whatever the agent appends meanwhile.
    pub fn each_sandbox(
        &self,
        cutoff_ms: u64,
        mut f: impl FnMut(&[UsageInterval], &HashMap<String, FirstRun>),
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let ids: Vec<String> = tx
            .prepare_cached("SELECT DISTINCT sandbox_id FROM intervals WHERE end_ms >= ?1")?
            .query_map([to_i64(cutoff_ms)], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let mut stmt = tx.prepare_cached(
            "SELECT body FROM intervals WHERE sandbox_id = ?1 AND end_ms >= ?2
             ORDER BY start_ms, seq",
        )?;
        for id in &ids {
            let group: Vec<UsageInterval> = stmt
                .query_map(params![id, to_i64(cutoff_ms)], |r| r.get::<_, String>(0))?
                .map(|b| Ok(serde_json::from_str(&b?)?))
                .collect::<Result<_>>()?;
            let first = if cutoff_ms == 0 {
                FirstRun::index(&group)
            } else {
                let first = self.first_run(id)?;
                first.map(|f| (id.clone(), f)).into_iter().collect()
            };
            f(&group, &first);
        }
        Ok(())
    }

    /// A sandbox's intervals that started at or after `from_ms`.
    pub fn read_sandbox_from(&self, sandbox_id: &str, from_ms: u64) -> Result<Vec<UsageInterval>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT body FROM intervals WHERE sandbox_id = ?1 AND start_ms >= ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![sandbox_id, to_i64(from_ms)], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|b| Ok(serde_json::from_str(&b?)?)).collect()
    }

    /// Delete the intervals of up to `limit` sandboxes whose intervals all
    /// ended before `cutoff_ms`. A sandbox that is still in use keeps its
    /// whole history, so its first interval (and with it `minimum_secs`)
    /// never moves. Returns the sandboxes and intervals deleted; call again
    /// until it returns no sandboxes.
    pub fn prune(&mut self, cutoff_ms: u64, limit: u32) -> Result<(usize, usize)> {
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT DISTINCT a.sandbox_id FROM intervals a WHERE a.end_ms < ?1
                 AND NOT EXISTS (SELECT 1 FROM intervals b
                                 WHERE b.sandbox_id = a.sandbox_id AND b.end_ms >= ?1)
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![to_i64(cutoff_ms), limit], |r| r.get(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let tx = self.conn.transaction()?;
        let mut rows = 0;
        for id in &ids {
            rows += tx.execute(
                "DELETE FROM intervals WHERE sandbox_id = ?1
                 AND NOT EXISTS (SELECT 1 FROM intervals
                                 WHERE sandbox_id = ?1 AND end_ms >= ?2)",
                params![id, to_i64(cutoff_ms)],
            )?;
        }
        tx.commit()?;
        Ok((ids.len(), rows))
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

/// A SQLite ledger opened for following: notices when another file takes
/// the path's place, which an open connection would otherwise hide.
pub struct LedgerFile {
    path: PathBuf,
    ledger: SqliteLedger,
    ledger_id: String,
    file: Option<(u64, u64)>,
}

impl LedgerFile {
    pub fn open(path: &Path) -> Result<Self> {
        let file = file_id(path);
        let ledger = SqliteLedger::open_existing(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            ledger_id: ledger.ledger_id()?,
            ledger,
            file,
        })
    }

    /// Reopen the file if it was replaced; true if this is now another
    /// ledger. While the path is missing the old file is kept.
    pub fn refresh(&mut self) -> Result<bool> {
        let now = file_id(&self.path);
        if now.is_some() && now != self.file {
            let old = std::mem::take(&mut self.ledger_id);
            match Self::open(&self.path) {
                Ok(f) => *self = f,
                Err(e) => {
                    self.ledger_id = old;
                    return Err(e);
                }
            }
            return Ok(self.ledger_id != old);
        }
        // Overwritten in place.
        let id = self.ledger.ledger_id()?;
        let changed = id != self.ledger_id;
        self.ledger_id = id;
        Ok(changed)
    }

    pub fn ledger(&self) -> &SqliteLedger {
        &self.ledger
    }

    pub fn ledger_id(&self) -> &str {
        &self.ledger_id
    }
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_id(_: &Path) -> Option<(u64, u64)> {
    None
}

fn to_i64(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}
