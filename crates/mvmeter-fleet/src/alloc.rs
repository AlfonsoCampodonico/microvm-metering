//! What the fleet cost, and who it belongs to.
//!
//! Each interval in the window is priced at cost (rate card per node type,
//! exact seconds, clipped to the window; no rounding, minimums or customer
//! adjustments). That is the **direct** cost of its owner. Three kinds of
//! shared cost are then spread by policy:
//!
//! - **VMM overhead**: a fixed reservation per sandbox for the VMM process
//!   (raw Firecracker or Cloud Hypervisor, where no pod overhead exists).
//!   By default each sandbox's owner pays its own.
//! - **Warm pool**: sandboxes booted ahead of demand, matched by a selector
//!   (default: label `pool=warm`). Shown as its own owner by default.
//! - **Idle capacity**: what each node cost while it was up (from its vCPUs
//!   and memory at the rate card) minus everything that ran on it. Shown as
//!   its own owner by default.
//!
//! With the defaults nothing is hidden inside a tenant's number; switch a
//! pool to `by_allocated`, `by_used` or `to_owner` to charge it out.

use std::collections::{BTreeMap, BTreeSet};

use mvmeter_core::{
    AllocationPolicy, CostRecord, PriceModel, RateCard, SandboxState, Selector, UsageInterval,
};
use serde::{Deserialize, Serialize};

use crate::store::NodeBoot;

/// Owner for intervals without the grouping field.
pub const UNATTRIBUTED: &str = "(unattributed)";
/// Owner for a pool spread by weights when nobody has any weight.
pub const UNALLOCATED: &str = "(unallocated)";

/// The `allocation` section of a price model file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationConfig {
    /// Who owns cost: `tenant` (default), `session`, `task`, `sandbox`,
    /// `node`, `runtime` or `label:<key>`.
    #[serde(default = "default_group_by")]
    pub group_by: String,
    #[serde(default)]
    pub vmm_overhead: VmmOverhead,
    /// `null` turns warm-pool detection off.
    #[serde(default = "default_warm_pool")]
    pub warm_pool: Option<WarmPool>,
    #[serde(default = "default_idle")]
    pub idle_capacity: AllocationPolicy,
}

/// Per-sandbox VMM reservation, priced like pod overhead: CPU while
/// running, memory while running or paused.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmmOverhead {
    #[serde(default)]
    pub cpu_millis: u64,
    #[serde(default)]
    pub mem_bytes: u64,
    /// `None`: each sandbox's owner pays its own VMM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<AllocationPolicy>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmPool {
    #[serde(rename = "match")]
    pub selector: Selector,
    pub policy: AllocationPolicy,
}

fn default_group_by() -> String {
    "tenant".into()
}

fn default_warm_pool() -> Option<WarmPool> {
    Some(WarmPool {
        selector: Selector {
            labels: [("pool".to_string(), "warm".to_string())].into(),
            ..Default::default()
        },
        policy: AllocationPolicy::ToOwner {
            owner: "(warm pool)".into(),
        },
    })
}

fn default_idle() -> AllocationPolicy {
    AllocationPolicy::ToOwner {
        owner: "(idle capacity)".into(),
    }
}

impl Default for AllocationConfig {
    fn default() -> Self {
        AllocationConfig {
            group_by: default_group_by(),
            vmm_overhead: VmmOverhead::default(),
            warm_pool: default_warm_pool(),
            idle_capacity: default_idle(),
        }
    }
}

#[derive(Deserialize)]
struct WithAllocation {
    #[serde(default)]
    allocation: AllocationConfig,
}

impl AllocationConfig {
    /// Read the `allocation` section of a price model file (defaults if
    /// there is none).
    pub fn from_price_model_json(s: &str) -> Result<Self, String> {
        let c = serde_json::from_str::<WithAllocation>(s)
            .map_err(|e| e.to_string())?
            .allocation;
        let problems = c.validate();
        if problems.is_empty() {
            Ok(c)
        } else {
            Err(problems.join("; "))
        }
    }

    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if owner_key(&self.group_by).is_none() {
            errs.push(format!("allocation.group_by {:?} is not tenant, session, task, sandbox, node, runtime or label:<key>", self.group_by));
        }
        if let Some(w) = &self.warm_pool {
            if w.selector == Selector::default() {
                errs.push(
                    "allocation.warm_pool.match is empty and would match every sandbox".into(),
                );
            }
        }
        errs
    }

    fn owner(&self, i: &UsageInterval) -> String {
        owner_key(&self.group_by)
            .and_then(|k| k(i))
            .unwrap_or_else(|| UNATTRIBUTED.into())
    }
}

type KeyFn = Box<dyn Fn(&UsageInterval) -> Option<String>>;

fn owner_key(group_by: &str) -> Option<KeyFn> {
    Some(match group_by {
        "tenant" => Box::new(|i| i.identity.tenant.clone()),
        "session" => Box::new(|i| i.identity.session.clone()),
        "task" => Box::new(|i| i.identity.task.clone()),
        "sandbox" => Box::new(|i| Some(i.sandbox_id.clone())),
        "node" => Box::new(|i| Some(i.node.clone())),
        "runtime" => Box::new(|i| Some(i.runtime.clone())),
        other => {
            let k = other.strip_prefix("label:")?.to_string();
            if k.is_empty() {
                return None;
            }
            Box::new(move |i| i.identity.labels.get(&k).cloned())
        }
    })
}

/// Cost of one owner over the window. All amounts in the price model's
/// currency.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct OwnerRow {
    pub owner: String,
    pub sandboxes: u64,
    pub intervals: u64,
    /// Allocated vCPUs while running.
    pub compute: f64,
    /// Allocated memory while running or paused.
    pub memory: f64,
    /// Kubernetes pod overhead (RuntimeClass), from the intervals.
    pub pod_overhead: f64,
    pub storage: f64,
    /// Snapshot storage held (see `Resources::snapshot_bytes`).
    pub snapshot: f64,
    pub egress: f64,
    /// The share of `compute` that sat idle (informational, inside compute).
    pub idle_compute: f64,
    /// VMM reservation, own or allocated.
    pub vmm_overhead: f64,
    /// Share of the warm pool.
    pub warm_pool: f64,
    /// Share of idle node capacity.
    pub idle_capacity: f64,
    pub total: f64,
}

impl OwnerRow {
    fn finish(&mut self) {
        self.total = self.compute
            + self.memory
            + self.pod_overhead
            + self.storage
            + self.snapshot
            + self.egress
            + self.vmm_overhead
            + self.warm_pool
            + self.idle_capacity;
    }

    fn add(&mut self, o: &OwnerRow) {
        self.sandboxes += o.sandboxes;
        self.intervals += o.intervals;
        self.compute += o.compute;
        self.memory += o.memory;
        self.pod_overhead += o.pod_overhead;
        self.storage += o.storage;
        self.snapshot += o.snapshot;
        self.egress += o.egress;
        self.idle_compute += o.idle_compute;
        self.vmm_overhead += o.vmm_overhead;
        self.warm_pool += o.warm_pool;
        self.idle_capacity += o.idle_capacity;
        self.total += o.total;
    }
}

/// One node over the window.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct NodeCapacity {
    pub node: String,
    pub instance_ids: Vec<String>,
    pub node_type: String,
    /// Seconds the node was up in the window, from its boots.
    pub up_secs: f64,
    /// vCPUs and memory of the node for `up_secs`, at its rate card.
    pub capacity: f64,
    /// vCPU, memory, pod overhead and VMM reservations of everything that
    /// ran on it (warm pool included).
    pub used: f64,
}

impl NodeCapacity {
    /// Capacity nothing used. Negative means the node was overcommitted.
    pub fn idle(&self) -> f64 {
        self.capacity - self.used
    }
}

/// Fleet cost over `[from_ms, to_ms)`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FleetReport {
    pub from_ms: u64,
    pub to_ms: u64,
    pub currency: String,
    pub group_by: String,
    /// Highest total first.
    pub rows: Vec<OwnerRow>,
    pub totals: OwnerRow,
    /// Nodes with observed capacity, by name.
    pub nodes: Vec<NodeCapacity>,
    /// Nodes that ran sandboxes but never reported capacity (no node info
    /// pulled): their idle capacity is unknown and missing from the totals.
    pub nodes_without_capacity: Vec<String>,
}

impl FleetReport {
    /// Capacity of every node with node info: what the meter thinks the
    /// instances cost.
    pub fn capacity(&self) -> f64 {
        self.nodes.iter().map(|n| n.capacity).sum()
    }
}

#[derive(Default)]
struct Weights {
    allocated: f64,
    used: f64,
}

/// Price and allocate `intervals` and `nodes` over `[from_ms, to_ms)`.
pub fn allocate(
    intervals: &[UsageInterval],
    nodes: &[NodeBoot],
    model: &PriceModel,
    cfg: &AllocationConfig,
    from_ms: u64,
    to_ms: u64,
) -> FleetReport {
    let mut rows: BTreeMap<String, OwnerRow> = BTreeMap::new();
    let mut sandboxes: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut weights: BTreeMap<String, Weights> = BTreeMap::new();
    let mut node_used: BTreeMap<&str, f64> = BTreeMap::new();
    let mut warm_pool = 0.0;
    let mut vmm_pool = 0.0;

    for i in intervals {
        let start = i.start_ms.max(from_ms);
        let end = i.end_ms.min(to_ms);
        if end <= start {
            continue;
        }
        let secs = (end - start) as f64 / 1000.0;
        let frac = (end - start) as f64 / (i.end_ms - i.start_ms) as f64;
        let card = model.card_for(&i.node);

        let mut c = CostRecord::price_secs(i, card, secs);
        c.egress *= frac;
        let vmm = vmm_cost(&cfg.vmm_overhead, i.state, card, secs);
        *node_used.entry(&i.node).or_default() += c.compute + c.memory + c.overhead + vmm;

        if cfg
            .warm_pool
            .as_ref()
            .is_some_and(|w| w.selector.matches(i))
        {
            warm_pool += c.total() + vmm;
            continue;
        }

        let owner = cfg.owner(i);
        let w = weights.entry(owner.clone()).or_default();
        w.allocated += c.compute + c.memory;
        w.used += used_cost(i, card, secs, frac);
        sandboxes
            .entry(owner.clone())
            .or_default()
            .insert(&i.sandbox_id);

        let row = rows.entry(owner.clone()).or_insert_with(|| OwnerRow {
            owner,
            ..Default::default()
        });
        row.intervals += 1;
        row.compute += c.compute;
        row.memory += c.memory;
        row.pod_overhead += c.overhead;
        row.storage += c.storage;
        row.snapshot += c.snapshot;
        row.egress += c.egress;
        row.idle_compute += c.idle_compute;
        if cfg.vmm_overhead.policy.is_some() {
            vmm_pool += vmm;
        } else {
            row.vmm_overhead += vmm;
        }
    }
    for (owner, s) in &sandboxes {
        if let Some(r) = rows.get_mut(owner) {
            r.sandboxes = s.len() as u64;
        }
    }

    // Node capacity over the window, one entry per node across its boots.
    let mut caps: BTreeMap<&str, NodeCapacity> = BTreeMap::new();
    for b in nodes {
        let up_ms = b.up_ms_in(from_ms, to_ms);
        let card = model.card_for(&b.node);
        let up = up_ms as f64 / 1000.0;
        let n = caps.entry(&b.node).or_insert_with(|| NodeCapacity {
            node: b.node.clone(),
            node_type: card.node_type.clone(),
            ..Default::default()
        });
        n.up_secs += up;
        n.capacity += card.cpu_cost(b.vcpus, up) + card.mem_cost(b.mem_bytes, up);
        if let Some(id) = &b.instance_id {
            if !n.instance_ids.contains(id) {
                n.instance_ids.push(id.clone());
            }
        }
    }
    let mut nodes_without_capacity = Vec::new();
    for (node, used) in &node_used {
        match caps.get_mut(node) {
            Some(n) => n.used = *used,
            None => nodes_without_capacity.push(node.to_string()),
        }
    }
    let idle_pool: f64 = caps.values().map(|n| n.idle().max(0.0)).sum();

    if let Some(w) = &cfg.warm_pool {
        spread(&mut rows, &weights, &w.policy, warm_pool, |r| {
            &mut r.warm_pool
        });
    }
    if let Some(p) = &cfg.vmm_overhead.policy {
        spread(&mut rows, &weights, p, vmm_pool, |r| &mut r.vmm_overhead);
    }
    spread(&mut rows, &weights, &cfg.idle_capacity, idle_pool, |r| {
        &mut r.idle_capacity
    });

    let mut totals = OwnerRow {
        owner: "TOTAL".into(),
        ..Default::default()
    };
    let mut rows: Vec<OwnerRow> = rows
        .into_values()
        .map(|mut r| {
            r.finish();
            r
        })
        .filter(|r| r.intervals > 0 || r.total != 0.0)
        .collect();
    for r in &rows {
        totals.add(r);
    }
    rows.sort_by(|a, b| b.total.total_cmp(&a.total).then(a.owner.cmp(&b.owner)));

    FleetReport {
        from_ms,
        to_ms,
        currency: model.currency.clone(),
        group_by: cfg.group_by.clone(),
        rows,
        totals,
        nodes: caps.into_values().collect(),
        nodes_without_capacity,
    }
}

fn vmm_cost(v: &VmmOverhead, state: SandboxState, card: &RateCard, secs: f64) -> f64 {
    let cpu = match state {
        SandboxState::Running => card.vcpu_second * v.cpu_millis as f64 / 1000.0 * secs,
        _ => 0.0,
    };
    let mem = match state {
        SandboxState::Snapshotted => 0.0,
        _ => card.mem_cost(v.mem_bytes, secs),
    };
    cpu + mem
}

/// What the interval actually consumed, in money: CPU time used and peak
/// memory held. Used only as a weight for `by_used`.
fn used_cost(i: &UsageInterval, card: &RateCard, secs: f64, frac: f64) -> f64 {
    let cpu = i.resources.cpu_usage_usec as f64 / 1e6 * frac * card.vcpu_second;
    let mem = match i.state {
        SandboxState::Snapshotted => 0.0,
        _ => card.mem_cost(i.resources.mem_peak_bytes, secs),
    };
    cpu + mem
}

fn spread(
    rows: &mut BTreeMap<String, OwnerRow>,
    weights: &BTreeMap<String, Weights>,
    policy: &AllocationPolicy,
    amount: f64,
    field: impl Fn(&mut OwnerRow) -> &mut f64,
) {
    if amount == 0.0 {
        return;
    }
    let mut give = |owner: &str, v: f64| {
        let r = rows.entry(owner.to_string()).or_insert_with(|| OwnerRow {
            owner: owner.to_string(),
            ..Default::default()
        });
        *field(r) += v;
    };
    let weight: fn(&Weights) -> f64 = match policy {
        AllocationPolicy::ToOwner { owner } => return give(owner, amount),
        AllocationPolicy::ByAllocated => |w| w.allocated,
        AllocationPolicy::ByUsed => |w| w.used,
    };
    let sum: f64 = weights.values().map(weight).sum();
    if sum <= 0.0 {
        return give(UNALLOCATED, amount);
    }
    for (owner, w) in weights {
        let share = weight(w) / sum;
        if share > 0.0 {
            give(owner, amount * share);
        }
    }
}
