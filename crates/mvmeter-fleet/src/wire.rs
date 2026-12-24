//! What `mvmeter serve` answers on `/v1/node` and `/v1/intervals`.

use mvmeter_core::UsageInterval;
use serde::{Deserialize, Serialize};

/// Default and maximum page size for `/v1/intervals`.
pub const DEFAULT_PAGE: u32 = 5_000;
pub const MAX_PAGE: u32 = 50_000;

/// One node and its ledger, as seen by `mvmeter serve` on that node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeInfo {
    /// Node name, as the agent writes it into each interval's `node`.
    pub node: String,
    /// The served ledger's ID (see `SqliteLedger::ledger_id`). A cursor is
    /// only valid for the ledger it was taken from.
    pub ledger_id: String,
    /// Online CPUs on the host.
    pub vcpus: u32,
    /// `MemTotal` of the host.
    pub mem_bytes: u64,
    /// When the host booted, from `btime` in `/proc/stat`.
    pub boot_ms: u64,
    /// Cloud instance ID, if the operator passed one (to match bill lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Highest `seq` in the ledger.
    pub max_seq: i64,
    /// Intervals still open, as if they ended now (see [`crate::open`]).
    /// Missing if the node cannot tell, or runs a version before 0.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<Vec<UsageInterval>>,
}

/// One page of `/v1/intervals?after=<seq>&limit=<n>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntervalsPage {
    pub node: String,
    pub ledger_id: String,
    /// Cursor for the next page: the `seq` of the last interval returned.
    pub next: i64,
    /// Highest `seq` in the ledger when the page was read.
    pub max: i64,
    pub intervals: Vec<UsageInterval>,
}

impl IntervalsPage {
    /// More rows are waiting after this page.
    pub fn has_more(&self) -> bool {
        self.next < self.max
    }
}
