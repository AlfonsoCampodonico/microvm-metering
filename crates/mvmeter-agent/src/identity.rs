//! Sidecar identity files.
//!
//! The orchestrator writes `<identity_dir>/<sandbox_id>.json` before it boots
//! the VM. Every field is optional:
//!
//! ```json
//! {"tenant": "acme", "session": "sess_9k2", "task": "build_4411",
//!  "labels": {"kind": "build"}, "vcpus": 2, "mem_mib": 4096, "tap": "tap-7f3a",
//!  "netns": "/var/run/netns/vm-7f3a", "snapshot_paths": ["/srv/snap/vm-7f3a"]}
//! ```

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Sidecar {
    pub tenant: Option<String>,
    pub session: Option<String>,
    pub task: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Allocated vCPUs (Firecracker `vcpu_count`).
    pub vcpus: Option<u32>,
    /// Allocated guest memory (Firecracker `mem_size_mib`).
    pub mem_mib: Option<u64>,
    /// Host tap device backing the guest NIC.
    pub tap: Option<String>,
    /// More taps, for guests with several NICs.
    #[serde(default)]
    pub taps: Vec<String>,
    /// Network namespace the taps live in (jailer `--netns`), when it is not
    /// the host's.
    pub netns: Option<PathBuf>,
    /// Files or directories of the sandbox's snapshot, measured on every
    /// `snapshot` event (see [`crate::snapshot`]).
    #[serde(default)]
    pub snapshot_paths: Vec<PathBuf>,
}

impl Sidecar {
    /// `tap` and `taps` together.
    pub fn all_taps(&self) -> Vec<String> {
        self.tap.iter().chain(&self.taps).cloned().collect()
    }

    /// Load the sidecar for `sandbox_id`, or an empty one if there is none.
    pub fn load(dir: Option<&Path>, sandbox_id: &str) -> Self {
        let Some(dir) = dir else {
            return Self::default();
        };
        let path = dir.join(format!("{sandbox_id}.json"));
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                eprintln!("mvmeter-agent: ignoring malformed {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }
}
