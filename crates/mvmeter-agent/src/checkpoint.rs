//! What the agent is metering, kept on disk so the next run can meter the
//! time in between instead of losing it.
//!
//! While running, the agent rewrites the file whenever the set of open
//! intervals changed, and once a minute: one [`Carried`] entry per open
//! interval, from the interval's start, plus the last counters seen. If the
//! agent is killed, the next run finds it there.
//!
//! On a graceful stop (SIGTERM, SIGINT, or an adapter ending) the agent
//! closes every open interval at the stop time and the entries start where
//! those ended.
//!
//! On the next start, when an adapter reports a carried sandbox as already
//! running (`partial_start`), the collector emits one interval from the
//! entry's time to now, measured from its counters. Nothing is counted
//! twice: an entry whose time the ledger already covers is dropped (see
//! [`crate::ledger::drop_covered`]).

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use mvmeter_core::{Identity, SandboxState, UsageInterval};

use crate::{adapter::SandboxMeta, cgroup, snapshot::Hold};
use serde::{Deserialize, Serialize};

/// Counters at the moment an interval was closed by the shutdown flush.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    pub cpu_usage_usec: u64,
    pub cpu_user_usec: u64,
    pub cpu_system_usec: u64,
    pub cpu_throttled_usec: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub io_read_ops: u64,
    pub io_write_ops: u64,
    pub oom_kills: u64,
    /// Host side of the tap: rx is what the guest sent.
    pub tap_rx_bytes: u64,
    pub tap_rx_packets: u64,
    pub tap_tx_bytes: u64,
    pub tap_tx_packets: u64,
}

impl Counters {
    /// The cgroup's part of them; the tap's stay zero.
    pub fn of_cgroup(cg: &Path) -> io::Result<Self> {
        let cpu = cgroup::cpu_stat(cg)?;
        let io = cgroup::io_stat(cg);
        Ok(Counters {
            cpu_usage_usec: cpu.usage_usec,
            cpu_user_usec: cpu.user_usec,
            cpu_system_usec: cpu.system_usec,
            cpu_throttled_usec: cpu.throttled_usec,
            io_read_bytes: io.rbytes,
            io_write_bytes: io.wbytes,
            io_read_ops: io.rios,
            io_write_ops: io.wios,
            oom_kills: cgroup::oom_kills(cg).unwrap_or(0),
            ..Default::default()
        })
    }
}

/// The last time a running agent read a sandbox's counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub at_ms: u64,
    pub counters: Counters,
    /// Memory peak of the open interval so far (or lifetime, see
    /// `mem_peak_lifetime`), for those who read the checkpoint meanwhile.
    #[serde(default)]
    pub mem_peak_bytes: u64,
}

/// One sandbox that was open when the agent stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Carried {
    pub runtime: String,
    pub sandbox_id: String,
    pub state: SandboxState,
    /// From when its use is not in the ledger yet, Unix epoch milliseconds:
    /// where the flushed interval ended, or the open one began.
    pub at_ms: u64,
    pub cgroup: PathBuf,
    /// Inode of the cgroup directory. A sandbox restarted under the same ID
    /// gets a new cgroup (and a new inode), so its counters are not ours.
    #[serde(default)]
    pub cgroup_ino: Option<u64>,
    /// Counters at `at_ms`.
    pub counters: Counters,
    pub identity: Identity,
    pub vcpus: u32,
    pub mem_bytes: u64,
    #[serde(default)]
    pub taps: Vec<String>,
    #[serde(default)]
    pub netns: Option<PathBuf>,
    #[serde(default)]
    pub overhead_cpu_millis: u64,
    #[serde(default)]
    pub overhead_mem_bytes: u64,
    /// Adapter-supplied metadata, restored on the partial start after the
    /// restart if the adapter does not send it again.
    #[serde(default)]
    pub meta: Option<SandboxMeta>,
    /// Snapshot storage the sandbox held (see [`crate::snapshot`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Hold>,
    /// The VMM had already exited and only the snapshot was being metered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vmm_exited: bool,
    /// Paused by the cgroup freezer, so the cgroup tells when it resumes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub frozen: bool,
    /// When the stretch that goes on at `at_ms` began, if it began earlier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_start_ms: Option<u64>,
    /// Set in checkpoints written while running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<Seen>,
}

impl Carried {
    /// Whether the cgroup directory is still the one it was.
    pub fn same_cgroup(&self) -> bool {
        self.cgroup_ino.is_none() || self.cgroup_ino == inode(&self.cgroup)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    /// When the checkpoint was written.
    pub written_ms: u64,
    /// Highest interval sequence number used per runtime, so interval IDs
    /// stay unique across restarts.
    #[serde(default)]
    pub seq: std::collections::BTreeMap<String, u64>,
    pub open: Vec<Carried>,
    /// Closed intervals the ledger did not accept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unwritten: Vec<UsageInterval>,
}

/// Default checkpoint path for a ledger: `<ledger>.open.json` next to it.
pub fn default_path(ledger: &Path) -> PathBuf {
    let mut s = ledger.as_os_str().to_owned();
    s.push(".open.json");
    PathBuf::from(s)
}

/// Inode of a directory, if it exists.
pub fn inode(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| m.ino())
}

/// Read the checkpoint at `path`. It stays there until it is overwritten, so
/// a start that fails loses nothing. A missing file is an empty checkpoint;
/// an unreadable one is reported and skipped, because refusing to start
/// would lose more than the gap.
pub fn load(path: &Path) -> Checkpoint {
    let loaded = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Checkpoint::default(),
        Err(e) => Err(e.to_string()),
        Ok(t) => serde_json::from_str(&t).map_err(|e| e.to_string()),
    };
    loaded.unwrap_or_else(|e| {
        eprintln!("mvmeter-agent: ignoring checkpoint {}: {e}", path.display());
        Checkpoint::default()
    })
}

/// Write `cp` to `path` atomically (temp file, fsync, rename).
pub fn write(path: &Path, cp: &Checkpoint) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = fs::File::create(&tmp)?;
        serde_json::to_writer(&mut f, cp)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(&dir.path().join("intervals.db"));
        assert!(path.ends_with("intervals.db.open.json"));
        let cp = Checkpoint {
            written_ms: 5,
            seq: [("firecracker".to_string(), 7)].into(),
            open: vec![],
            unwritten: vec![],
        };
        write(&path, &cp).unwrap();
        assert_eq!(load(&path).seq["firecracker"], 7);
        assert_eq!(load(&path).written_ms, 5);
    }

    #[test]
    fn garbage_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cp.json");
        fs::write(&path, "not json").unwrap();
        assert!(load(&path).open.is_empty());
    }
}
