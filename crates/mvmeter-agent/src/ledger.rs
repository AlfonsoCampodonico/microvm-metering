//! Interval ledger the agent appends to: JSON lines (one object per line)
//! or SQLite, picked by the path's extension (see `mvmeter_store::Format`).

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use mvmeter_core::UsageInterval;
use mvmeter_store::{Format, SqliteLedger};

pub struct Ledger {
    sink: Sink,
}

enum Sink {
    Lines(Box<dyn Write + Send>),
    Sqlite(SqliteLedger),
}

impl Ledger {
    /// Open `path` for appending, creating it and its directory if needed.
    pub fn open(path: &Path) -> io::Result<Self> {
        if Format::detect(path) == Format::Sqlite {
            let db = SqliteLedger::open(path).map_err(io::Error::other)?;
            return Ok(Self {
                sink: Sink::Sqlite(db),
            });
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file: File = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            sink: Sink::Lines(Box::new(file)),
        })
    }

    pub fn stdout() -> Self {
        Self {
            sink: Sink::Lines(Box::new(io::stdout())),
        }
    }

    /// Append one interval and flush (or commit), so a crash loses at most
    /// the open ones.
    pub fn append(&mut self, interval: &UsageInterval) -> io::Result<()> {
        match &mut self.sink {
            Sink::Lines(out) => {
                serde_json::to_writer(&mut *out, interval)?;
                out.write_all(b"\n")?;
                out.flush()
            }
            Sink::Sqlite(db) => db.append(interval).map(drop).map_err(io::Error::other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvmeter_core::{Identity, Resources, SandboxState};

    fn interval(id: &str) -> UsageInterval {
        UsageInterval {
            interval_id: id.into(),
            sandbox_id: "vm1".into(),
            node: "n".into(),
            runtime: "firecracker".into(),
            state: SandboxState::Running,
            start_ms: 0,
            end_ms: 1_000,
            identity: Identity::default(),
            resources: Resources::default(),
            flags: vec![],
        }
    }

    #[test]
    fn writes_sqlite_when_path_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/intervals.db");
        let mut l = Ledger::open(&path).unwrap();
        l.append(&interval("a")).unwrap();
        l.append(&interval("b")).unwrap();
        let got = mvmeter_store::read(&path, 0).unwrap();
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn writes_json_lines_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intervals.jsonl");
        Ledger::open(&path).unwrap().append(&interval("a")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1);
    }
}
