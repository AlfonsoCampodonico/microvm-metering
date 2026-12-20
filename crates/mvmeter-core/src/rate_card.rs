use serde::{Deserialize, Serialize};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Unit prices for one node type. Static file or cloud pricing API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateCard {
    pub node_type: String,
    pub vcpu_second: f64,
    pub gib_second: f64,
    pub gb_month_stored: f64,
    pub gb_egress: f64,
}

impl RateCard {
    /// Compute cost of holding `vcpu` vCPUs for `secs` seconds.
    pub fn cpu_cost(&self, vcpu: u32, secs: f64) -> f64 {
        vcpu as f64 * secs * self.vcpu_second
    }

    /// Memory cost of holding `bytes` for `secs` seconds.
    pub fn mem_cost(&self, bytes: u64, secs: f64) -> f64 {
        bytes as f64 / GIB * secs * self.gib_second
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
        }
    }
}
