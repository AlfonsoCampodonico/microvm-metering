//! Fleet aggregator.
//!
//! Every node runs `mvmeter serve` next to its agent. The aggregator pulls
//! each node's ledger page by page with a `seq` cursor and appends the
//! intervals to a fleet ledger (the same SQLite schema, plus cursor and node
//! tables). Interval IDs are unique, so a page pulled twice adds nothing.
//!
//! On top of the fleet ledger:
//!
//! - [`alloc`] prices a time window and spreads shared cost (VMM overhead,
//!   warm pools, idle node capacity) over owners by policy.
//! - [`reconcile`] compares what the meter says each node cost against the
//!   cloud bill.
//!
//! Network transport lives in the `mvmeter` binary; this crate only defines
//! the wire format and a [`pull::Source`] trait, so it stays testable.

pub mod alloc;
pub mod host;
pub mod open;
pub mod pull;
pub mod reconcile;
pub mod store;
pub mod wire;

pub use alloc::{AllocationConfig, FleetReport, OwnerRow};
pub use pull::{pull_once, LocalSource, PullStats, Source};
pub use reconcile::{Bill, Reconciliation};
pub use store::{FleetStore, NodeBoot};
pub use wire::{IntervalsPage, NodeInfo};
