use std::path::PathBuf;

/// Lifecycle transitions a runtime adapter can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleKind {
    Start,
    Pause,
    Resume,
    Snapshot,
    Restore,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEvent {
    pub sandbox_id: String,
    pub kind: LifecycleKind,
    /// Unix epoch milliseconds, taken as close to the transition as possible.
    pub at_ms: u64,
    /// The sandbox's cgroup v2 directory.
    pub cgroup_path: PathBuf,
    /// The sandbox was already running when the agent first saw it, so the
    /// interval start (and its CPU baseline) is the agent's, not the VM's.
    pub partial_start: bool,
    /// The whole run happened before the agent could observe it (the cgroup
    /// was already empty again with CPU time on it). The start time is
    /// unknown, so the interval is near zero length, but its CPU and memory
    /// counters are complete because the cgroup was fresh.
    pub missed_start: bool,
}

/// A thin per-runtime shim (Firecracker, Cloud Hypervisor, Kata, ...).
///
/// Everything runtime-specific lives in the adapter; the collector, ledger
/// and pricing stay runtime-agnostic.
pub trait RuntimeAdapter {
    /// Short runtime name written into each interval, e.g. `"firecracker"`.
    fn name(&self) -> &'static str;

    /// Block until the next lifecycle event. `Ok(None)` means the source ended.
    fn next_event(&mut self) -> std::io::Result<Option<LifecycleEvent>>;
}
