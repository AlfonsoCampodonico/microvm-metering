use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::IdleStretches;

/// Lifecycle state a sandbox was in for the duration of an interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Running,
    Paused,
    Snapshotted,
}

/// Who the usage belongs to. Stamped by the orchestrator, resolved by the
/// aggregator. A session may span several sandboxes (pause, snapshot, restore).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub tenant: Option<String>,
    pub session: Option<String>,
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// Allocated and consumed resources over the interval.
///
/// Counters are deltas over the interval. Fields added after v0 default to
/// zero when read, so older ledgers still parse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    pub vcpu_alloc: u32,
    pub cpu_usage_usec: u64,
    pub mem_alloc_bytes: u64,
    #[serde(default)]
    pub mem_peak_bytes: u64,
    #[serde(default)]
    pub disk_bytes: u64,
    #[serde(default)]
    pub net_tx_bytes: u64,
    #[serde(default)]
    pub net_rx_bytes: u64,

    /// `cpu.stat` `user_usec` delta.
    #[serde(default)]
    pub cpu_user_usec: u64,
    /// `cpu.stat` `system_usec` delta.
    #[serde(default)]
    pub cpu_system_usec: u64,
    /// `cpu.stat` `throttled_usec` delta: time the guest wanted CPU but hit
    /// its `cpu.max` quota.
    #[serde(default)]
    pub cpu_throttled_usec: u64,
    /// `memory.swap.peak` over the interval (or lifetime, see flags).
    #[serde(default)]
    pub mem_swap_peak_bytes: u64,
    /// `memory.events` `oom_kill` delta.
    #[serde(default)]
    pub oom_kills: u64,
    /// `io.stat` `rbytes`, summed over devices.
    #[serde(default)]
    pub io_read_bytes: u64,
    /// `io.stat` `wbytes`, summed over devices.
    #[serde(default)]
    pub io_write_bytes: u64,
    /// `io.stat` `rios`, summed over devices.
    #[serde(default)]
    pub io_read_ops: u64,
    /// `io.stat` `wios`, summed over devices.
    #[serde(default)]
    pub io_write_ops: u64,
    /// Packets the guest sent.
    #[serde(default)]
    pub net_tx_packets: u64,
    /// Packets the guest received.
    #[serde(default)]
    pub net_rx_packets: u64,

    /// CPU the runtime reserves on top of the workload, in millicores
    /// (Kubernetes pod overhead, e.g. the Kata VMM and shim). Not part of
    /// `vcpu_alloc`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub overhead_cpu_millis: u64,
    /// Memory the runtime reserves on top of the workload (pod overhead).
    /// Not part of `mem_alloc_bytes`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub overhead_mem_bytes: u64,

    /// Snapshot storage held on the node during the interval (memory file,
    /// VM state, disk diffs), in bytes actually allocated on disk. Held from
    /// the `snapshot` event until the snapshot is restored, discarded or
    /// deleted, whatever state the sandbox is in, and after its VMM has
    /// exited. Priced per GB-month as the `snapshot` cost component.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub snapshot_bytes: u64,
    /// Snapshot storage held in object storage (e.g. S3) during the
    /// interval, as the orchestrator reported it. Counted on top of
    /// `snapshot_bytes`: a snapshot can be on the node and uploaded at once.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub snapshot_object_bytes: u64,

    /// When, within a running interval, the sandbox sat idle, from the
    /// agent's idle sampler. Absent when sampling was off or not possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<IdleStretches>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One sandbox, in one state, between two lifecycle events.
///
/// Timestamps are Unix epoch milliseconds, in memory and on the wire (see
/// `spec/usage-interval.schema.json`). CloudEvents add RFC 3339 copies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageInterval {
    pub interval_id: String,
    pub sandbox_id: String,
    pub node: String,
    pub runtime: String,
    pub state: SandboxState,
    pub start_ms: u64,
    pub end_ms: u64,
    pub identity: Identity,
    pub resources: Resources,
    /// Data-quality markers, e.g. `partial_start` when the agent started
    /// after the sandbox did, or `stats_lost` when the cgroup vanished
    /// before its final counters could be read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    /// Set when this interval continues an earlier one in the same state
    /// with nothing in between: the agent restarted, or it closed a long
    /// interval to write it down. It is when that stretch began, so pricing
    /// can round and apply minimums to the stretch as if it had never been
    /// split. Absent on an interval that begins at a real transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_start_ms: Option<u64>,
}

impl UsageInterval {
    /// Wall-clock length of the interval in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.end_ms.saturating_sub(self.start_ms) as f64 / 1000.0
    }

    /// When the unbroken stretch in this state that the interval belongs to
    /// began: its own start, unless it continues an earlier interval.
    pub fn run_start(&self) -> u64 {
        self.run_start_ms
            .map_or(self.start_ms, |r| r.min(self.start_ms))
    }

    /// CPU used divided by CPU allocated over the interval, in `[0, 1]`.
    ///
    /// This is what makes idle reporting possible: an agent waiting on a
    /// model call shows a low active ratio while still paying for its vCPUs.
    pub fn active_ratio(&self) -> f64 {
        let alloc_usec = self.resources.vcpu_alloc as f64 * self.duration_secs() * 1_000_000.0;
        if alloc_usec <= 0.0 {
            return 0.0;
        }
        (self.resources.cpu_usage_usec as f64 / alloc_usec).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> UsageInterval {
        UsageInterval {
            interval_id: "01JFX".into(),
            sandbox_id: "vm-7f3a".into(),
            node: "node-a".into(),
            runtime: "firecracker".into(),
            state: SandboxState::Running,
            start_ms: 0,
            end_ms: 10_000,
            identity: Identity::default(),
            resources: Resources {
                vcpu_alloc: 2,
                cpu_usage_usec: 5_000_000,
                ..Default::default()
            },
            flags: vec![],
            run_start_ms: None,
        }
    }

    #[test]
    fn active_ratio_is_used_over_allocated() {
        // 2 vCPU * 10 s = 20 CPU-seconds allocated; 5 used.
        assert!((sample().active_ratio() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn v0_resources_still_parse() {
        let v0 = r#"{"vcpu_alloc":2,"cpu_usage_usec":1,"mem_alloc_bytes":3,
            "mem_peak_bytes":4,"disk_bytes":0,"net_tx_bytes":5,"net_rx_bytes":6}"#;
        let r: Resources = serde_json::from_str(v0).unwrap();
        assert_eq!(r.net_rx_bytes, 6);
        assert_eq!(r.io_write_bytes, 0);
    }

    #[test]
    fn round_trips_through_json() {
        let i = sample();
        let s = serde_json::to_string(&i).unwrap();
        assert_eq!(serde_json::from_str::<UsageInterval>(&s).unwrap(), i);
    }
}
