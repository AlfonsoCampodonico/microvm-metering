use serde::{Deserialize, Serialize};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const SECS_PER_MONTH: f64 = 30.0 * 86_400.0;

/// Unit prices for one node type. Static file or cloud pricing API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateCard {
    pub node_type: String,
    pub vcpu_second: f64,
    pub gib_second: f64,
    pub gb_month_stored: f64,
    pub gb_egress: f64,
    /// Price of snapshot storage per GB-month, when snapshots live on a
    /// different tier than sandbox disks (e.g. object storage). Defaults to
    /// `gb_month_stored`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_gb_month: Option<f64>,
    /// Price of snapshots kept in object storage (e.g. S3) per GB-month.
    /// Defaults to `snapshot_gb_month`, then `gb_month_stored`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_gb_month: Option<f64>,
}

impl RateCard {
    /// Prices that cannot be right; empty means valid.
    pub fn validate(&self) -> Vec<String> {
        [
            ("vcpu_second", Some(self.vcpu_second)),
            ("gib_second", Some(self.gib_second)),
            ("gb_month_stored", Some(self.gb_month_stored)),
            ("gb_egress", Some(self.gb_egress)),
            ("snapshot_gb_month", self.snapshot_gb_month),
            ("object_gb_month", self.object_gb_month),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .filter(|(_, v)| !v.is_finite() || *v < 0.0)
        .map(|(k, v)| format!("rate card {:?} has invalid {k} {v}", self.node_type))
        .collect()
    }

    /// Compute cost of holding `vcpu` vCPUs for `secs` seconds.
    pub fn cpu_cost(&self, vcpu: u32, secs: f64) -> f64 {
        vcpu as f64 * secs * self.vcpu_second
    }

    /// Memory cost of holding `bytes` for `secs` seconds.
    pub fn mem_cost(&self, bytes: u64, secs: f64) -> f64 {
        bytes as f64 / GIB * secs * self.gib_second
    }

    /// Storage cost of holding `bytes` of disk for `secs` seconds, with a
    /// month counted as 30 days.
    pub fn storage_cost(&self, bytes: u64, secs: f64) -> f64 {
        bytes as f64 / 1e9 * secs / SECS_PER_MONTH * self.gb_month_stored
    }

    /// Cost of holding `bytes` of snapshots on the node for `secs` seconds.
    pub fn snapshot_cost(&self, bytes: u64, secs: f64) -> f64 {
        let rate = self.snapshot_gb_month.unwrap_or(self.gb_month_stored);
        bytes as f64 / 1e9 * secs / SECS_PER_MONTH * rate
    }

    /// Cost of holding `bytes` of snapshots in object storage for `secs`.
    pub fn snapshot_object_cost(&self, bytes: u64, secs: f64) -> f64 {
        let rate = self
            .object_gb_month
            .or(self.snapshot_gb_month)
            .unwrap_or(self.gb_month_stored);
        bytes as f64 / 1e9 * secs / SECS_PER_MONTH * rate
    }

    /// Egress cost for `bytes` sent.
    pub fn egress_cost(&self, bytes: u64) -> f64 {
        bytes as f64 / 1e9 * self.gb_egress
    }
}

impl Default for RateCard {
    /// Illustrative on-demand prices (roughly a general-purpose x86 instance
    /// split per vCPU and per GiB). Replace with your own rate card.
    fn default() -> Self {
        RateCard {
            node_type: "example".into(),
            vcpu_second: 0.000_011_6,
            gib_second: 0.000_001_3,
            gb_month_stored: 0.08,
            gb_egress: 0.09,
            snapshot_gb_month: None,
            object_gb_month: None,
        }
    }
}
