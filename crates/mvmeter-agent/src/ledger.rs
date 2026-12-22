//! Interval ledger the agent appends to: JSON lines (one object per line)
//! or SQLite, picked by the path's extension (see `mvmeter_store::Format`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

use mvmeter_core::UsageInterval;
use mvmeter_store::{Format, SqliteLedger};

use crate::checkpoint::Checkpoint;

pub struct Ledger {
    sink: Sink,
}

enum Sink {
    Lines {
        out: Box<dyn Write + Send>,
        /// The file ends in half a line, left by a crash or a full disk.
        torn: bool,
    },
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
            sink: Sink::Lines {
                out: Box::new(file),
                torn: ends_mid_line(path),
            },
        })
    }

    pub fn stdout() -> Self {
        Self {
            sink: Sink::Lines {
                out: Box::new(io::stdout()),
                torn: false,
            },
        }
    }

    /// Append one interval and flush (or commit), so a crash loses at most
    /// the open ones.
    pub fn append(&mut self, interval: &UsageInterval) -> io::Result<()> {
        match &mut self.sink {
            Sink::Lines { out, torn } => {
                // One write per line, on a line of its own.
                let mut line = Vec::new();
                if *torn {
                    line.push(b'\n');
                }
                serde_json::to_writer(&mut line, interval)?;
                line.push(b'\n');
                *torn = true;
                out.write_all(&line)?;
                out.flush()?;
                *torn = false;
                Ok(())
            }
            Sink::Sqlite(db) => db.append(interval).map(drop).map_err(io::Error::other),
        }
    }
}

fn ends_mid_line(path: &Path) -> bool {
    let last = || -> io::Result<u8> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::End(-1))?;
        let mut b = [0];
        f.read_exact(&mut b)?;
        Ok(b[0])
    };
    // An empty file has no last byte.
    last().is_ok_and(|b| b != b'\n')
}

/// Closed intervals kept in memory while the ledger refuses them.
const MAX_BACKLOG: usize = 50_000;

/// A ledger that keeps what it could not write and tries again, so a full
/// disk for a while costs nothing.
pub struct Writer {
    ledger: Ledger,
    backlog: VecDeque<UsageInterval>,
    last_try: Instant,
    /// Standard output: nobody to retry for once it is closed.
    fail_fast: bool,
}

impl Writer {
    pub const RETRY_EVERY: Duration = Duration::from_secs(5);

    pub fn new(ledger: Ledger, fail_fast: bool) -> Self {
        Writer {
            ledger,
            backlog: VecDeque::new(),
            last_try: Instant::now(),
            fail_fast,
        }
    }

    /// Append `i`, or keep it for later.
    pub fn append(&mut self, i: UsageInterval) -> io::Result<()> {
        if self.fail_fast {
            return self.ledger.append(&i);
        }
        if self.backlog.len() >= MAX_BACKLOG {
            if let Some(old) = self.backlog.pop_front() {
                spill(&old);
            }
        }
        let first = self.backlog.is_empty();
        self.backlog.push_back(i);
        if first || self.last_try.elapsed() >= Self::RETRY_EVERY {
            self.flush();
        }
        Ok(())
    }

    /// Try to write what is waiting, oldest first.
    pub fn flush(&mut self) {
        self.last_try = Instant::now();
        let waiting = self.backlog.len();
        while let Some(i) = self.backlog.front() {
            if let Err(e) = self.ledger.append(i) {
                eprintln!(
                    "mvmeter-agent: writing the ledger: {e}; {} intervals wait in memory",
                    self.backlog.len()
                );
                return;
            }
            self.backlog.pop_front();
        }
        if waiting > 1 {
            eprintln!("mvmeter-agent: ledger works again; wrote {waiting} waiting intervals");
        }
    }

    pub fn waiting(&self) -> impl ExactSizeIterator<Item = &UsageInterval> {
        self.backlog.iter()
    }

    /// When to call [`Writer::flush`] next, if anything is waiting.
    pub fn retry_in(&self) -> Option<Duration> {
        (!self.backlog.is_empty())
            .then(|| Self::RETRY_EVERY.saturating_sub(self.last_try.elapsed()))
    }
}

/// Last resort for an interval no file takes: the log, as a line that
/// `mvmeter import` reads.
pub fn spill(i: &UsageInterval) {
    eprintln!("{}", serde_json::to_string(i).unwrap_or_default());
}

/// How much of a JSON-lines ledger [`drop_covered`] looks at, from its end.
const TAIL: u64 = 64 << 20;

/// Drop from `cp` what the ledger at `path` already has: the checkpoint may
/// be a moment older than the last intervals written, or have been replayed
/// by a run that could not replace it.
pub fn drop_covered(path: &Path, cp: &mut Checkpoint) -> io::Result<()> {
    if cp.open.is_empty() && cp.unwritten.is_empty() {
        return Ok(());
    }
    let mut from: HashMap<String, u64> = HashMap::new();
    for c in &cp.open {
        let at = from.entry(c.sandbox_id.clone()).or_insert(c.at_ms);
        *at = c.at_ms.min(*at);
    }
    let ids: HashSet<String> = cp.unwritten.iter().map(|i| i.interval_id.clone()).collect();
    let mut found = Vec::new();
    let mut keep = |i: UsageInterval| {
        if ids.contains(&i.interval_id)
            || from.get(&i.sandbox_id).is_some_and(|at| i.start_ms >= *at)
        {
            found.push(i);
        }
    };
    if Format::detect(path) == Format::Sqlite {
        let db = SqliteLedger::open(path).map_err(io::Error::other)?;
        for (id, at) in &from {
            db.read_sandbox_from(id, *at)
                .map_err(io::Error::other)?
                .into_iter()
                .for_each(&mut keep);
        }
        for id in &ids {
            db.get(id)
                .map_err(io::Error::other)?
                .into_iter()
                .for_each(&mut keep);
        }
    } else {
        let mut f = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
        for line in BufReader::new(f.take(TAIL)).split(b'\n') {
            // The first line may be cut, others torn: not ours to report.
            if let Ok(i) = serde_json::from_slice(&line?) {
                keep(i);
            }
        }
    }
    cp.unwritten
        .retain(|u| !found.iter().any(|i| i.interval_id == u.interval_id));
    cp.open.retain(|c| {
        let covered = found.iter().any(|i| {
            i.sandbox_id == c.sandbox_id
                && i.runtime == c.runtime
                && i.start_ms >= c.at_ms
                && (i.end_ms > c.at_ms || i.flags.iter().any(|f| f == "missed_stop"))
        });
        if covered {
            eprintln!(
                "mvmeter-agent: {}: the ledger is ahead of the checkpoint; starting it as partial",
                c.sandbox_id
            );
        }
        !covered
    });
    Ok(())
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
            run_start_ms: None,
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

    #[test]
    fn a_torn_line_costs_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intervals.jsonl");
        Ledger::open(&path).unwrap().append(&interval("a")).unwrap();
        let whole = std::fs::read(&path).unwrap();
        // The agent died halfway through the second line.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&whole[..whole.len() / 2]).unwrap();
        let mut l = Ledger::open(&path).unwrap();
        l.append(&interval("b")).unwrap();
        l.append(&interval("c")).unwrap();
        let ids: Vec<_> = mvmeter_store::read(&path, 0)
            .unwrap()
            .into_iter()
            .map(|i| i.interval_id)
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn a_full_disk_keeps_intervals_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intervals.jsonl");
        let full = Ledger::open(Path::new("/dev/full")).unwrap();
        let mut w = Writer::new(full, false);
        w.append(interval("a")).unwrap();
        w.append(interval("b")).unwrap();
        assert_eq!(w.waiting().len(), 2);
        assert!(w.retry_in().is_some());
        // Space again.
        w.ledger = Ledger::open(&path).unwrap();
        w.flush();
        assert_eq!(w.waiting().len(), 0);
        assert_eq!(mvmeter_store::read(&path, 0).unwrap().len(), 2);
    }

    #[test]
    fn stdout_failures_are_not_kept() {
        let full = Ledger::open(Path::new("/dev/full")).unwrap();
        assert!(Writer::new(full, true).append(interval("a")).is_err());
    }
}
