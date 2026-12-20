use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    pub vcpu_alloc: u32,
    pub cpu_usage_usec: u64,
    pub mem_alloc_bytes: u64,
    pub mem_peak_bytes: u64,
    pub disk_bytes: u64,
    pub net_tx_bytes: u64,
    pub net_rx_bytes: u64,
}

/// One sandbox, in one state, between two lifecycle events.
///
/// Timestamps are Unix epoch milliseconds to keep the core dependency-free;
/// the wire format (see `spec/usage-interval.schema.json`) uses RFC 3339.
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
}

impl UsageInterval {
    /// Wall-clock length of the interval in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.end_ms.saturating_sub(self.start_ms) as f64 / 1000.0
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
        }
    }

    #[test]
    fn active_ratio_is_used_over_allocated() {
        // 2 vCPU * 10 s = 20 CPU-seconds allocated; 5 used.
        assert!((sample().active_ratio() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn round_trips_through_json() {
        let i = sample();
        let s = serde_json::to_string(&i).unwrap();
        assert_eq!(serde_json::from_str::<UsageInterval>(&s).unwrap(), i);
    }
}
