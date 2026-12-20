//! What the agent was metering when it stopped, so the next run can meter
//! the gap instead of losing it.
//!
//! On a graceful stop (SIGTERM, SIGINT, or an adapter ending) the agent
//! closes every open interval at the stop time and writes one [`Carried`]
//! entry per sandbox: the counters it closed at, the state the sandbox was
//! in, and which cgroup it was. On the next start, when an adapter reports
//! that sandbox as already running (`partial_start`), the collector emits
//! one interval covering the gap, from the stop time to now, measured from
//! the carried counters. Nothing is counted twice: the gap starts where the
//! flushed interval ended, and the new interval starts where the gap ends.
//!
//! The file is read once at start and removed, so a later crash never
//! replays it.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use mvmeter_core::{Identity, SandboxState};

use crate::{adapter::SandboxMeta, snapshot::Hold};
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

/// One sandbox that was open when the agent stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Carried {
    pub runtime: String,
    pub sandbox_id: String,
    pub state: SandboxState,
    /// When the flushed interval ended, Unix epoch milliseconds.
    pub at_ms: u64,
    pub cgroup: PathBuf,
    /// Inode of the cgroup directory. A sandbox restarted under the same ID
    /// gets a new cgroup (and a new inode), so its counters are not ours.
    #[serde(default)]
    pub cgroup_ino: Option<u64>,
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

/// Read and remove the checkpoint at `path`. A missing file is an empty
/// checkpoint; an unreadable one is reported and skipped, because refusing
/// to start would lose more than the gap.
pub fn take(path: &Path) -> Checkpoint {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Checkpoint::default(),
        Err(e) => {
            eprintln!("mvmeter-agent: ignoring checkpoint {}: {e}", path.display());
            return Checkpoint::default();
        }
    };
    if let Err(e) = fs::remove_file(path) {
        eprintln!(
            "mvmeter-agent: cannot remove checkpoint {}: {e}; ignoring it so it is never replayed twice",
            path.display()
        );
        return Checkpoint::default();
    }
    match serde_json::from_str(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mvmeter-agent: ignoring checkpoint {}: {e}", path.display());
            Checkpoint::default()
        }
    }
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
    fn take_reads_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(&dir.path().join("intervals.db"));
        assert!(path.ends_with("intervals.db.open.json"));
        let cp = Checkpoint {
            written_ms: 5,
            seq: [("firecracker".to_string(), 7)].into(),
            open: vec![],
        };
        write(&path, &cp).unwrap();
        assert_eq!(take(&path).seq["firecracker"], 7);
        assert!(!path.exists());
        assert_eq!(take(&path).written_ms, 0);
    }

    #[test]
    fn garbage_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cp.json");
        fs::write(&path, "not json").unwrap();
        assert!(take(&path).open.is_empty());
        assert!(!path.exists());
    }
}
