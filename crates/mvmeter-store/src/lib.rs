//! Interval ledgers.
//!
//! Two formats, picked by path:
//!
//! - **JSON lines** (`*.jsonl`, anything else): append-only, one interval per
//!   line. Easy to ship and grep; every read is a full scan.
//! - **SQLite** (`*.db`, `*.sqlite`, `*.sqlite3`, or an existing SQLite
//!   file): one row per interval in WAL mode, so the agent writes while
//!   `mvmeter` reads. Window queries use an index on `end_ms`, re-inserting
//!   an interval is a no-op, and a [`Follower`] reads only rows added since
//!   its last call.
//!
//! Cost records are never stored: they are derived from intervals and a
//! price model, so changing prices never needs a migration.

mod jsonl;
mod sqlite;

use std::{collections::HashMap, fmt, io, path::Path};

pub use jsonl::{parse_jsonl, JsonlTail};
pub use rusqlite;
pub use sqlite::{insert as insert_interval, LedgerFile, Page, SqliteLedger};

use mvmeter_core::{FirstRun, UsageInterval};

/// Ledger file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Jsonl,
    Sqlite,
}

impl Format {
    /// Format for `path`: SQLite by extension or by the file's header,
    /// JSON lines otherwise. `-` (stdio) is JSON lines.
    pub fn detect(path: &Path) -> Format {
        if path.as_os_str() == "-" {
            return Format::Jsonl;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "db" | "sqlite" | "sqlite3") {
            return Format::Sqlite;
        }
        let mut header = [0u8; 16];
        let is_sqlite = std::fs::File::open(path)
            .and_then(|mut f| io::Read::read_exact(&mut f, &mut header))
            .is_ok()
            && &header == b"SQLite format 3\0";
        if is_sqlite {
            Format::Sqlite
        } else {
            Format::Jsonl
        }
    }
}

/// Store errors.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    /// The SQLite file was written by a newer schema than this build knows.
    Schema(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Sqlite(e) => write!(f, "sqlite: {e}"),
            Error::Json(e) => write!(f, "json: {e}"),
            Error::Schema(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Sqlite(e) => Some(e),
            Error::Json(e) => Some(e),
            Error::Schema(_) => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sqlite(e)
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Read every interval that ended at or after `cutoff_ms` (0 for all).
pub fn read(path: &Path, cutoff_ms: u64) -> Result<Vec<UsageInterval>> {
    Ok(read_priced(path, cutoff_ms)?.0)
}

/// What [`read_priced`] returns: the intervals, and each of their
/// sandboxes' first stretch.
pub type WithFirstRuns = (Vec<UsageInterval>, HashMap<String, FirstRun>);

/// Like [`read`], plus each sandbox's first stretch in the whole ledger, so
/// `PriceModel::price_with` prices a window the way it prices everything.
pub fn read_priced(path: &Path, cutoff_ms: u64) -> Result<WithFirstRuns> {
    match Format::detect(path) {
        Format::Sqlite => {
            let db = SqliteLedger::open_existing(path)?;
            let intervals = db.read(cutoff_ms)?;
            if cutoff_ms == 0 {
                let first = FirstRun::index(&intervals);
                return Ok((intervals, first));
            }
            let mut first = HashMap::new();
            for i in &intervals {
                if !first.contains_key(&i.sandbox_id) {
                    if let Some(f) = db.first_run(&i.sandbox_id)? {
                        first.insert(i.sandbox_id.clone(), f);
                    }
                }
            }
            Ok((intervals, first))
        }
        Format::Jsonl => {
            let (mut all, _) = if path.as_os_str() == "-" {
                parse_jsonl(io::stdin().lock())?
            } else {
                parse_jsonl(io::BufReader::new(std::fs::File::open(path)?))?
            };
            let first = FirstRun::index(&all);
            all.retain(|i| i.end_ms >= cutoff_ms);
            Ok((all, first))
        }
    }
}

/// Call `f` once per sandbox that has intervals ending at or after
/// `cutoff_ms`, with those intervals in time order and the sandbox's first
/// stretch in the whole ledger. The same data as [`read_priced`], but from
/// SQLite only one sandbox is in memory at a time. JSON lines are read whole.
pub fn each_sandbox(
    path: &Path,
    cutoff_ms: u64,
    mut f: impl FnMut(&[UsageInterval], &HashMap<String, FirstRun>),
) -> Result<()> {
    if Format::detect(path) == Format::Sqlite {
        return SqliteLedger::open_existing(path)?.each_sandbox(cutoff_ms, f);
    }
    let (mut all, first) = read_priced(path, cutoff_ms)?;
    all.sort_by(|a, b| (&a.sandbox_id, a.start_ms).cmp(&(&b.sandbox_id, b.start_ms)));
    for group in all.chunk_by(|a, b| a.sandbox_id == b.sandbox_id) {
        f(group, &first);
    }
    Ok(())
}

/// Rows a [`Follower`] returns per poll of a SQLite ledger.
const FOLLOW_PAGE: u32 = 5_000;

/// Reads a ledger incrementally: [`Follower::poll`] returns the intervals
/// written since the previous call, a bounded batch at a time.
pub enum Follower {
    Jsonl(JsonlTail),
    Sqlite { file: LedgerFile, after: i64 },
}

impl Follower {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(match Format::detect(path) {
            Format::Sqlite => Follower::Sqlite {
                file: LedgerFile::open(path)?,
                after: 0,
            },
            Format::Jsonl => Follower::Jsonl(JsonlTail::new(path)),
        })
    }

    /// Where the follower is in a SQLite ledger: its ID and the last `seq`
    /// read. `None` for JSON lines.
    pub fn position(&self) -> Option<(&str, i64)> {
        match self {
            Follower::Jsonl(_) => None,
            Follower::Sqlite { file, after } => Some((file.ledger_id(), *after)),
        }
    }

    /// Continue from a saved [`Follower::position`]. False (and no change)
    /// if it belongs to another ledger.
    pub fn resume(&mut self, ledger_id: &str, seq: i64) -> Result<bool> {
        let Follower::Sqlite { file, after } = self else {
            return Ok(false);
        };
        if file.ledger_id() != ledger_id || file.ledger().max_seq()? < seq {
            return Ok(false);
        }
        *after = seq;
        Ok(true)
    }

    /// The next intervals. Call again until it returns an empty batch, which
    /// means everything has been read. `Ok(None)` means the ledger was
    /// replaced or truncated: start over from an empty aggregate, then poll
    /// again to read it from the top.
    pub fn poll(&mut self) -> Result<Option<Vec<UsageInterval>>> {
        match self {
            Follower::Jsonl(t) => t.poll(),
            Follower::Sqlite { file, after } => {
                if file.refresh()? || file.ledger().max_seq()? < *after {
                    *after = 0;
                    return Ok(None);
                }
                let page = file.ledger().read_page(*after, FOLLOW_PAGE)?;
                *after = page.next;
                Ok(Some(page.intervals))
            }
        }
    }
}
