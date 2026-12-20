use serde::{Deserialize, Serialize};

use crate::{Identity, RateCard, SandboxState, UsageInterval};

/// How shared overhead (VMM memory, warm pools, idle node capacity,
/// snapshot storage) is spread across owners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AllocationPolicy {
    /// Proportional to allocated resources.
    ByAllocated,
    /// Proportional to consumed resources.
    ByUsed,
    /// Charged entirely to a named owner (e.g. a platform team).
    ToOwner { owner: String },
}

/// Interval x rate card x policy. Derived, never stored as truth: it can be
/// rebuilt from the interval ledger at any time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostRecord {
    pub interval_id: String,
    pub identity: Identity,
    pub compute: f64,
    pub memory: f64,
    pub egress: f64,
    /// The share of `compute` spent while the sandbox sat idle.
    pub idle_compute: f64,
}

impl CostRecord {
    pub fn total(&self) -> f64 {
        self.compute + self.memory + self.egress
    }

    /// Price one interval. Overhead allocation happens at the aggregator,
    /// across many intervals, and is not applied here.
    pub fn price(interval: &UsageInterval, rates: &RateCard) -> Self {
        let secs = interval.duration_secs();
        let r = &interval.resources;
        // Paused and snapshotted sandboxes hold no vCPUs.
        let compute = match interval.state {
            SandboxState::Running => rates.cpu_cost(r.vcpu_alloc, secs),
            _ => 0.0,
        };
        let memory = match interval.state {
            SandboxState::Snapshotted => 0.0,
            _ => rates.mem_cost(r.mem_alloc_bytes, secs),
        };
        CostRecord {
            interval_id: interval.interval_id.clone(),
            identity: interval.identity.clone(),
            compute,
            memory,
            egress: rates.egress_cost(r.net_tx_bytes),
            idle_compute: compute * (1.0 - interval.active_ratio()),
        }
    }
}

/// Cost summed over a group of intervals (a session, tenant, task, ...).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Rollup {
    pub intervals: u64,
    pub sandboxes: u64,
    pub wall_secs: f64,
    pub cpu_alloc_secs: f64,
    pub cpu_used_secs: f64,
    pub total: f64,
    pub idle_compute: f64,
}

impl Rollup {
    pub fn add(&mut self, interval: &UsageInterval, cost: &CostRecord) {
        self.intervals += 1;
        self.wall_secs += interval.duration_secs();
        if interval.state == SandboxState::Running {
            self.cpu_alloc_secs += interval.resources.vcpu_alloc as f64 * interval.duration_secs();
        }
        self.cpu_used_secs += interval.resources.cpu_usage_usec as f64 / 1e6;
        self.total += cost.total();
        self.idle_compute += cost.idle_compute;
    }

    /// CPU used over CPU allocated across the whole group.
    pub fn active_ratio(&self) -> f64 {
        if self.cpu_alloc_secs <= 0.0 {
            0.0
        } else {
            (self.cpu_used_secs / self.cpu_alloc_secs).clamp(0.0, 1.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Resources, UsageInterval};

    fn rates() -> RateCard {
        RateCard {
            node_type: "t".into(),
            vcpu_second: 1.0,
            gib_second: 0.0,
            gb_month_stored: 0.0,
            gb_egress: 0.0,
        }
    }

    fn interval(state: SandboxState) -> UsageInterval {
        UsageInterval {
            interval_id: "i".into(),
            sandbox_id: "s".into(),
            node: "n".into(),
            runtime: "firecracker".into(),
            state,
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
    fn running_interval_pays_for_allocated_vcpus_and_reports_idle() {
        let c = CostRecord::price(&interval(SandboxState::Running), &rates());
        assert_eq!(c.compute, 20.0); // 2 vCPU * 10 s * $1
        assert_eq!(c.idle_compute, 15.0); // 75% idle
    }

    #[test]
    fn paused_interval_pays_no_compute() {
        let c = CostRecord::price(&interval(SandboxState::Paused), &rates());
        assert_eq!(c.compute, 0.0);
    }
}
