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

use std::{fmt, io, path::Path};

pub use jsonl::{parse_jsonl, JsonlTail};
pub use rusqlite;
pub use sqlite::{insert as insert_interval, Page, SqliteLedger};

use mvmeter_core::UsageInterval;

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
    match Format::detect(path) {
        Format::Sqlite => SqliteLedger::open_existing(path)?.read(cutoff_ms),
        Format::Jsonl => {
            let all = if path.as_os_str() == "-" {
                parse_jsonl(io::stdin().lock())?
            } else {
                parse_jsonl(io::BufReader::new(std::fs::File::open(path)?))?
            };
            Ok(all.into_iter().filter(|i| i.end_ms >= cutoff_ms).collect())
        }
    }
}

/// Reads a ledger incrementally: each [`Follower::poll`] returns only the
/// intervals written since the previous call (the first call returns all).
pub enum Follower {
    Jsonl(JsonlTail),
    Sqlite { ledger: SqliteLedger, after: i64 },
}

impl Follower {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(match Format::detect(path) {
            Format::Sqlite => Follower::Sqlite {
                ledger: SqliteLedger::open_existing(path)?,
                after: 0,
            },
            Format::Jsonl => Follower::Jsonl(JsonlTail::new(path)),
        })
    }

    /// New intervals since the last poll. `Ok(None)` means the ledger was
    /// replaced or truncated: start over from an empty aggregate, then poll
    /// again to read it from the top.
    pub fn poll(&mut self) -> Result<Option<Vec<UsageInterval>>> {
        match self {
            Follower::Jsonl(t) => t.poll(),
            Follower::Sqlite { ledger, after } => {
                let (rows, last) = ledger.read_after(*after)?;
                if last < *after {
                    // Rows only ever get added; a lower max means a new file.
                    *after = 0;
                    return Ok(None);
                }
                *after = last;
                Ok(Some(rows))
            }
        }
    }
}
