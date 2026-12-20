//! Snapshot storage held by a sandbox.
//!
//! A snapshot (memory file, VM state, disk diffs) costs storage from the
//! moment it is written until it is restored, discarded or deleted, and it
//! usually outlives the VMM that wrote it: the orchestrator snapshots a
//! paused VM, kills the VMM and restores later, maybe much later. The
//! collector keeps one [`Hold`] per sandbox and stamps its size on every
//! interval while it lasts, including a `snapshotted` interval that stays
//! open after the VMM is gone.
//!
//! Size comes from either:
//!
//! - **paths** (files or directories) the agent can stat. It counts bytes
//!   allocated on disk (`st_blocks`), not apparent size, so a sparse
//!   Firecracker memory file or diff snapshot costs what it really takes.
//!   The hold ends by itself once every path is gone.
//! - **bytes** given by the orchestrator, for snapshots the agent cannot
//!   see (object storage, another host). Such a hold ends on `discard`, or
//!   when a new VMM starts or restores under the same sandbox ID.

use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// What the orchestrator said about a snapshot it just wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotRef {
    /// Files or directories that make up the snapshot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PathBuf>,
    /// Size, when the agent cannot read the paths itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl SnapshotRef {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.bytes.is_none()
    }
}

/// Snapshot storage a sandbox holds now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hold {
    /// Paths to measure. Every snapshot of the sandbox adds its own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PathBuf>,
    /// Size the orchestrator reported, if any. With paths, the larger of
    /// the two counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported: Option<u64>,
    /// Last size measured or reported.
    pub bytes: u64,
}

impl Hold {
    /// Fold in a new snapshot of the same sandbox (e.g. a diff snapshot on
    /// top of a full one). Reported bytes replace the previous report: they
    /// are the total the orchestrator holds for the sandbox now.
    pub fn add(&mut self, r: &SnapshotRef) {
        for p in &r.paths {
            if !self.paths.contains(p) {
                self.paths.push(p.clone());
            }
        }
        if r.bytes.is_some() {
            self.reported = r.bytes;
        }
    }

    /// Whether the agent can tell on its own when the snapshot is gone.
    pub fn watched(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Measure again. `None` means the snapshot is gone: every path has
    /// been deleted (only possible for a watched hold).
    pub fn refresh(&mut self) -> Option<u64> {
        let measured = match self.watched() {
            true => allocated_bytes(&self.paths)?,
            false => 0,
        };
        self.bytes = measured.max(self.reported.unwrap_or(0));
        Some(self.bytes)
    }
}

/// Bytes allocated on disk by `paths`, walking directories (without
/// following symlinks). `None` if none of them exists.
pub fn allocated_bytes(paths: &[PathBuf]) -> Option<u64> {
    let mut any = false;
    let mut total = 0;
    for p in paths {
        match walk(p) {
            Ok(n) => {
                any = true;
                total += n;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                // Unreadable but present: count what we can and keep the hold.
                eprintln!("mvmeter-agent: snapshot {}: {e}", p.display());
                any = true;
            }
        }
    }
    any.then_some(total)
}

fn walk(p: &Path) -> io::Result<u64> {
    let m = fs::symlink_metadata(p)?;
    if !m.is_dir() {
        return Ok(m.blocks() * 512);
    }
    let mut total = 0;
    for entry in fs::read_dir(p)? {
        match walk(&entry?.path()) {
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn counts_allocated_not_apparent_size() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("mem");
        let mut f = fs::File::create(&mem).unwrap();
        // 64 MiB apparent, one 1 MiB extent actually written.
        f.seek(SeekFrom::Start(32 << 20)).unwrap();
        f.write_all(&vec![1u8; 1 << 20]).unwrap();
        f.set_len(64 << 20).unwrap();
        f.sync_all().unwrap();
        let n = allocated_bytes(&[mem]).unwrap();
        assert!(n >= 1 << 20, "{n}");
        assert!(n < 8 << 20, "sparse file counted at apparent size: {n}");
    }

    #[test]
    fn walks_directories_and_notices_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap");
        fs::create_dir_all(snap.join("nested")).unwrap();
        fs::write(snap.join("state.json"), vec![0u8; 10_000]).unwrap();
        fs::write(snap.join("nested/memory-ranges"), vec![1u8; 100_000]).unwrap();
        let mut h = Hold::default();
        h.add(&SnapshotRef {
            paths: vec![snap.clone(), dir.path().join("never-written")],
            bytes: None,
        });
        assert!(h.watched());
        let n = h.refresh().unwrap();
        assert!(n >= 110_000, "{n}");
        fs::remove_dir_all(&snap).unwrap();
        assert_eq!(h.refresh(), None);
    }

    #[test]
    fn reported_bytes_hold_until_released_and_are_a_floor() {
        let mut h = Hold::default();
        h.add(&SnapshotRef {
            paths: vec![],
            bytes: Some(5_000),
        });
        assert!(!h.watched());
        assert_eq!(h.refresh(), Some(5_000));
        h.add(&SnapshotRef {
            paths: vec![],
            bytes: Some(7_000),
        });
        assert_eq!(h.refresh(), Some(7_000));
    }
}
