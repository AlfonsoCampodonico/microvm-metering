//! Per-host collector.
//!
//! Lifecycle times are never polled. A [`RuntimeAdapter`] reports lifecycle events; the
//! [`Collector`] closes the open interval for that sandbox with a cgroup v2
//! read (`cpu.stat`, `memory.peak`, `memory.swap.peak`, `memory.events`,
//! `io.stat`) plus the counters of the VM's tap devices, and opens the next
//! one. A 20-second sandbox that starts and stops between two metric
//! scrapes is still measured exactly.
//!
//! The one periodic read is the optional idle sampler
//! ([`Collector::with_idle_sampler`]): `cpu.stat` of each running sandbox
//! every tick, to record when it sat idle, not how much it used.

pub mod adapter;
pub mod cgroup;
pub mod checkpoint;
pub mod cloud_hypervisor;
pub mod collector;
pub mod firecracker;
pub mod identity;
pub mod kata;
pub mod kube;
pub mod ledger;
pub mod net;
pub mod notify;
pub mod pod;
pub mod shutdown;
pub mod snapshot;

pub use adapter::{Feed, LifecycleEvent, LifecycleKind, RuntimeAdapter, SandboxMeta};
pub use collector::{Collector, IdleSampler};

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
