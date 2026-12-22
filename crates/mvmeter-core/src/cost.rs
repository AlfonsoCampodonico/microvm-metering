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
    /// Disk held by the sandbox (rootfs, overlay, snapshot), per GB-month.
    #[serde(default)]
    pub storage: f64,
    /// The share of `compute` spent while the sandbox sat idle.
    pub idle_compute: f64,
    /// CPU and memory the runtime reserves on top of the workload (pod
    /// overhead), priced like `compute` and `memory` but kept apart.
    #[serde(default)]
    pub overhead: f64,
    /// Snapshot storage held during the interval, per GB-month.
    #[serde(default)]
    pub snapshot: f64,
}

impl CostRecord {
    pub fn total(&self) -> f64 {
        self.compute + self.memory + self.egress + self.storage + self.overhead + self.snapshot
    }

    /// Price one interval. Overhead allocation happens at the aggregator,
    /// across many intervals, and is not applied here.
    pub fn price(interval: &UsageInterval, rates: &RateCard) -> Self {
        Self::price_secs(interval, rates, interval.duration_secs())
    }

    /// Price one interval as if it lasted `secs` billable seconds (after
    /// rounding and minimums; see [`crate::PriceModel`]). The idle share
    /// still comes from the measured active ratio.
    pub fn price_secs(interval: &UsageInterval, rates: &RateCard, secs: f64) -> Self {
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
        let overhead_cpu = match interval.state {
            SandboxState::Running => {
                rates.vcpu_second * r.overhead_cpu_millis as f64 / 1000.0 * secs
            }
            _ => 0.0,
        };
        let overhead_mem = match interval.state {
            SandboxState::Snapshotted => 0.0,
            _ => rates.mem_cost(r.overhead_mem_bytes, secs),
        };
        CostRecord {
            interval_id: interval.interval_id.clone(),
            identity: interval.identity.clone(),
            compute,
            memory,
            egress: rates.egress_cost(r.net_tx_bytes),
            storage: rates.storage_cost(r.disk_bytes, secs),
            idle_compute: compute * (1.0 - interval.active_ratio()),
            overhead: overhead_cpu + overhead_mem,
            snapshot: rates.snapshot_cost(r.snapshot_bytes, secs)
                + rates.snapshot_object_cost(r.snapshot_object_bytes, secs),
        }
    }
}

impl CostRecord {
    /// Multiply every cost component by `m` (discounts, markups).
    pub fn scale(&mut self, m: f64) {
        self.compute *= m;
        self.memory *= m;
        self.egress *= m;
        self.storage *= m;
        self.idle_compute *= m;
        self.overhead *= m;
        self.snapshot *= m;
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
            snapshot_gb_month: None,
            object_gb_month: None,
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
            run_start_ms: None,
        }
    }

    #[test]
    fn running_interval_pays_for_allocated_vcpus_and_reports_idle() {
        let c = CostRecord::price(&interval(SandboxState::Running), &rates());
        assert_eq!(c.compute, 20.0); // 2 vCPU * 10 s * $1
        assert_eq!(c.idle_compute, 15.0); // 75% idle
    }

    #[test]
    fn disk_is_priced_per_gb_month_in_any_state() {
        let mut r = rates();
        r.gb_month_stored = 1.0;
        let mut i = interval(SandboxState::Snapshotted);
        i.resources.disk_bytes = 1_000_000_000;
        i.end_ms = 30 * 86_400 * 1000; // one 30-day month
        let c = CostRecord::price(&i, &r);
        assert!((c.storage - 1.0).abs() < 1e-9);
        assert_eq!(c.compute, 0.0);
    }

    #[test]
    fn paused_interval_pays_no_compute() {
        let c = CostRecord::price(&interval(SandboxState::Paused), &rates());
        assert_eq!(c.compute, 0.0);
    }

    #[test]
    fn pod_overhead_is_its_own_component_and_in_the_total() {
        let mut r = rates();
        r.gib_second = 1.0;
        let mut i = interval(SandboxState::Running);
        i.resources.overhead_cpu_millis = 250;
        i.resources.overhead_mem_bytes = 1 << 29; // 0.5 GiB
        let c = CostRecord::price(&i, &r);
        assert_eq!(c.compute, 20.0);
        // 0.25 vCPU * 10 s + 0.5 GiB * 10 s
        assert!((c.overhead - 7.5).abs() < 1e-9);
        assert!((c.total() - 27.5).abs() < 1e-9);
        // Overhead is not idle workload time.
        assert_eq!(c.idle_compute, 15.0);

        i.state = SandboxState::Paused;
        let c = CostRecord::price(&i, &r);
        assert!((c.overhead - 5.0).abs() < 1e-9); // memory only
    }

    #[test]
    fn snapshot_storage_is_its_own_component_in_any_state() {
        let mut r = rates();
        r.gb_month_stored = 0.10;
        let mut i = interval(SandboxState::Snapshotted);
        i.resources.snapshot_bytes = 2_000_000_000; // 2 GB
        i.end_ms = 15 * 86_400 * 1000; // half a month
        let c = CostRecord::price(&i, &r);
        assert!((c.snapshot - 0.10).abs() < 1e-9);
        assert_eq!(c.storage, 0.0);
        assert!((c.total() - 0.10).abs() < 1e-9);

        // A snapshot kept while the sandbox runs on is still paid for.
        i.state = SandboxState::Running;
        assert!((CostRecord::price(&i, &r).snapshot - 0.10).abs() < 1e-9);

        // Its own rate, when snapshots live on another tier.
        r.snapshot_gb_month = Some(0.02);
        assert!((CostRecord::price(&i, &r).snapshot - 0.02).abs() < 1e-9);

        // On the node and uploaded at once: both are paid, each at its rate.
        i.resources.snapshot_object_bytes = 1_000_000_000;
        r.object_gb_month = Some(0.046);
        assert!((CostRecord::price(&i, &r).snapshot - (0.02 + 0.023)).abs() < 1e-9);
        // Without an object rate, the snapshot rate applies.
        r.object_gb_month = None;
        assert!((CostRecord::price(&i, &r).snapshot - (0.02 + 0.01)).abs() < 1e-9);
    }
}
