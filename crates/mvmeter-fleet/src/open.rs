//! Intervals that are still open on a node.
//!
//! An interval reaches the ledger only when it closes, so a sandbox that has
//! been running since the last rollover is in no ledger yet. The agent keeps
//! what is open in its checkpoint (`<ledger>.open.json`); `mvmeter serve`
//! reads it there and reports each open interval as if it ended now. The
//! fleet store keeps only the latest answer per node, apart from the ledger:
//! these intervals still grow, and the closed ones replace them.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};
use serde::Deserialize;

/// The agent reads every open sandbox's counters and rewrites the checkpoint
/// once a minute, and within seconds of a change. Something seen this
/// recently is still there.
const FRESH_MS: u64 = 150_000;

/// The parts of the agent's checkpoint needed here (written by
/// `mvmeter_agent::checkpoint`, which only builds on Linux).
#[derive(Deserialize)]
struct Checkpoint {
    written_ms: u64,
    open: Vec<Entry>,
    /// Closed, but not in the ledger yet.
    #[serde(default)]
    unwritten: Vec<UsageInterval>,
}

#[derive(Deserialize)]
struct Entry {
    runtime: String,
    sandbox_id: String,
    state: SandboxState,
    at_ms: u64,
    counters: Counters,
    identity: Identity,
    vcpus: u32,
    mem_bytes: u64,
    #[serde(default)]
    overhead_cpu_millis: u64,
    #[serde(default)]
    overhead_mem_bytes: u64,
    #[serde(default)]
    snapshot: Option<Hold>,
    #[serde(default)]
    vmm_exited: bool,
    #[serde(default)]
    run_start_ms: Option<u64>,
    /// Missing in what a stopping agent leaves: those intervals are closed.
    #[serde(default)]
    seen: Option<Seen>,
}

#[derive(Deserialize)]
struct Counters {
    cpu_usage_usec: u64,
    /// Host side of the tap: rx is what the guest sent.
    tap_rx_bytes: u64,
    tap_tx_bytes: u64,
}

#[derive(Deserialize)]
struct Seen {
    at_ms: u64,
    counters: Counters,
    #[serde(default)]
    mem_peak_bytes: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Hold {
    bytes: u64,
    object_bytes: u64,
}

/// Where the agent keeps its checkpoint unless told otherwise.
pub fn default_checkpoint(ledger: &Path) -> PathBuf {
    let mut s = ledger.as_os_str().to_owned();
    s.push(".open.json");
    PathBuf::from(s)
}

/// What the agent's checkpoint at `path` says is open, up to `now_ms`.
/// `None` if there is no checkpoint.
pub fn read(path: &Path, node: &str, now_ms: u64) -> io::Result<Option<Vec<UsageInterval>>> {
    let text = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        t => t?,
    };
    let cp: Checkpoint = serde_json::from_str(&text)?;
    let mut out = cp.unwritten;
    let written_ms = cp.written_ms;
    out.extend(
        cp.open
            .into_iter()
            .filter_map(|e| e.interval(node, written_ms, now_ms)),
    );
    Ok(Some(out))
}

impl Entry {
    fn interval(self, node: &str, written_ms: u64, now_ms: u64) -> Option<UsageInterval> {
        let seen = self.seen?;
        // Nothing is read from a sandbox whose VMM is gone.
        let seen_ms = if self.vmm_exited {
            written_ms
        } else {
            seen.at_ms
        };
        let end_ms = if now_ms.saturating_sub(seen_ms) <= FRESH_MS {
            now_ms.max(seen_ms)
        } else {
            seen_ms
        };
        if end_ms <= self.at_ms {
            return None;
        }
        let hold = self.snapshot.unwrap_or_default();
        let (from, to) = (&self.counters, &seen.counters);
        Some(UsageInterval {
            interval_id: format!("{}-{}-open", self.sandbox_id, self.at_ms),
            sandbox_id: self.sandbox_id,
            node: node.to_string(),
            runtime: self.runtime,
            state: self.state,
            start_ms: self.at_ms,
            end_ms,
            identity: self.identity,
            resources: Resources {
                vcpu_alloc: self.vcpus,
                mem_alloc_bytes: self.mem_bytes,
                mem_peak_bytes: seen.mem_peak_bytes,
                cpu_usage_usec: to.cpu_usage_usec.saturating_sub(from.cpu_usage_usec),
                net_tx_bytes: to.tap_rx_bytes.saturating_sub(from.tap_rx_bytes),
                net_rx_bytes: to.tap_tx_bytes.saturating_sub(from.tap_tx_bytes),
                overhead_cpu_millis: self.overhead_cpu_millis,
                overhead_mem_bytes: self.overhead_mem_bytes,
                snapshot_bytes: hold.bytes,
                snapshot_object_bytes: hold.object_bytes,
                ..Default::default()
            },
            flags: vec![],
            run_start_ms: self.run_start_ms,
        })
    }
}

/// `open` without the time `closed` already covers: a node may close an
/// interval between the two reads, or have reported it before a rollover.
pub fn not_closed(open: Vec<UsageInterval>, closed: &[UsageInterval]) -> Vec<UsageInterval> {
    if open.is_empty() {
        return open;
    }
    let mut until: HashMap<(&str, &str, &str), u64> = HashMap::new();
    for c in closed {
        let end = until
            .entry((&c.node, &c.runtime, &c.sandbox_id))
            .or_default();
        *end = c.end_ms.max(*end);
    }
    open.into_iter()
        .filter_map(|mut i| {
            let end = until
                .get(&(i.node.as_str(), i.runtime.as_str(), i.sandbox_id.as_str()))
                .copied()
                .unwrap_or(0);
            if end >= i.end_ms {
                return None;
            }
            if end > i.start_ms {
                let left = (i.end_ms - end) as f64 / (i.end_ms - i.start_ms) as f64;
                let part = |n: u64| (n as f64 * left) as u64;
                let r = &mut i.resources;
                r.cpu_usage_usec = part(r.cpu_usage_usec);
                r.net_tx_bytes = part(r.net_tx_bytes);
                r.net_rx_bytes = part(r.net_rx_bytes);
                i.start_ms = end;
            }
            Some(i)
        })
        .collect()
}
