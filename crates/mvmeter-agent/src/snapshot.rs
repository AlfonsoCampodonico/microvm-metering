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
//! A snapshot has up to two parts, priced apart:
//!
//! - **On the node**: paths (files or directories) the agent can stat. It
//!   counts bytes allocated on disk (`st_blocks`), not apparent size, so a
//!   sparse Firecracker memory file or diff snapshot costs what it really
//!   takes. This part ends by itself once every path is gone.
//! - **In object storage** (e.g. S3): a size the orchestrator reports, since
//!   the agent cannot see it. It ends on `discard`, on a report of 0, or
//!   when a new VMM starts or restores under the same sandbox ID (a restore
//!   consumes the uploaded copy).
//!
//! The hold lasts while either part does.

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
    /// Files or directories on the node that make up the snapshot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PathBuf>,
    /// Bytes the sandbox's snapshots now take in object storage. Replaces
    /// the previous report; 0 says the uploaded copy is gone.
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
    /// Paths on the node still to measure. Every snapshot of the sandbox
    /// adds its own; they are dropped once none of them exists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PathBuf>,
    /// Bytes on the node, as last measured.
    pub bytes: u64,
    /// Bytes in object storage, as last reported.
    pub object_bytes: u64,
}

impl Hold {
    /// Fold in a new snapshot of the same sandbox (e.g. a diff on top of a
    /// full one, or the report that it was uploaded).
    pub fn add(&mut self, r: &SnapshotRef) {
        for p in &r.paths {
            if !self.paths.contains(p) {
                self.paths.push(p.clone());
            }
        }
        if let Some(b) = r.bytes {
            self.object_bytes = b;
        }
    }

    /// Whether part of it is on the node, where the agent can tell on its
    /// own when it is gone.
    pub fn watched(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Nothing held any more.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.object_bytes == 0
    }

    /// What it holds now: (on the node, in object storage).
    pub fn sizes(&self) -> (u64, u64) {
        (self.bytes, self.object_bytes)
    }

    /// Measure the node part again; once none of its paths exists, the node
    /// part is gone for good. Returns whether anything is still held.
    pub fn refresh(&mut self) -> bool {
        if self.watched() {
            match allocated_bytes(&self.paths) {
                Some(n) => self.bytes = n,
                None => {
                    self.paths.clear();
                    self.bytes = 0;
                }
            }
        }
        !self.is_empty()
    }

    /// A restore or a new VMM consumed the uploaded copy.
    pub fn release_object(&mut self) {
        self.object_bytes = 0;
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
        assert!(h.refresh());
        assert!(h.bytes >= 110_000, "{h:?}");
        fs::remove_dir_all(&snap).unwrap();
        assert!(!h.refresh());
        assert!(h.is_empty());
    }

    #[test]
    fn node_and_object_parts_are_held_apart() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("snap.mem");
        fs::write(&mem, vec![1u8; 100_000]).unwrap();
        let mut h = Hold::default();
        h.add(&SnapshotRef {
            paths: vec![mem.clone()],
            bytes: None,
        });
        assert!(h.refresh());
        // Uploaded later: a report on top of the files.
        h.add(&SnapshotRef {
            paths: vec![],
            bytes: Some(40_000),
        });
        assert_eq!(h.sizes().1, 40_000);
        assert!(h.sizes().0 >= 100_000);
        // The node copy is deleted; the uploaded one is still paid for.
        fs::remove_file(&mem).unwrap();
        assert!(h.refresh());
        assert_eq!(h.sizes(), (0, 40_000));
        h.release_object();
        assert!(h.is_empty());
    }
}
