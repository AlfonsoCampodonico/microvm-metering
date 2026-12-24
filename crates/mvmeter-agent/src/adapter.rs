use std::path::PathBuf;

use mvmeter_core::Identity;

use crate::{checkpoint::Counters, snapshot::SnapshotRef};

/// Lifecycle transitions a runtime adapter can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleKind {
    Start,
    Pause,
    Resume,
    Snapshot,
    Restore,
    Stop,
    /// The sandbox's snapshot was deleted (or will never be restored), so
    /// its storage stops counting. See [`crate::snapshot`].
    Discard,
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
    /// counters are complete: they are those of the cgroup less `counted`.
    pub missed_start: bool,
    /// Who the sandbox belongs to and what it was given, when the adapter
    /// knows (e.g. from the Kubernetes pod). `None` falls back to the
    /// identity sidecar and the cgroup limits. Read on `Start` and on every
    /// later transition, so an adapter that learns it late can still fill it.
    pub meta: Option<Box<SandboxMeta>>,
    /// On `Snapshot`: where the snapshot is, or how big it is, so its
    /// storage can be metered until it is restored or deleted.
    pub snapshot: Option<SnapshotRef>,
    /// On a `Start` with a baseline of zero (`missed_start`, or
    /// [`SandboxMeta::cgroup_fresh`]): what earlier runs in the same cgroup
    /// used, already metered, so it is not counted again.
    pub counted: Option<Box<Counters>>,
}

/// Identity and allocation an adapter got from its orchestrator.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SandboxMeta {
    pub identity: Identity,
    /// Workload vCPUs (not counting overhead).
    pub vcpus: Option<u32>,
    /// Workload memory in bytes (not counting overhead).
    pub mem_bytes: Option<u64>,
    /// Runtime overhead, e.g. Kubernetes `spec.overhead.cpu`, in millicores.
    pub overhead_cpu_millis: u64,
    /// Runtime overhead memory, e.g. `spec.overhead.memory`.
    pub overhead_mem_bytes: u64,
    /// Data-quality markers to put on every interval of this sandbox.
    pub flags: Vec<String>,
    /// The adapter saw the cgroup created, so every counter in it started
    /// at zero. A `Start` then takes a zero baseline even if it is reported
    /// a little late (e.g. while the adapter waited for pod metadata).
    pub cgroup_fresh: bool,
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

/// What event sources send to the agent's main loop.
#[derive(Debug)]
pub enum Feed {
    /// A lifecycle event for the named runtime.
    Event(&'static str, LifecycleEvent),
    /// The named adapter stopped (its source ended or failed).
    Ended(&'static str),
    /// The agent was asked to stop (signal number); see [`crate::shutdown`].
    Shutdown(i32),
}

/// Run `adapter` on its own thread, forwarding each event tagged with the
/// adapter's runtime name, then [`Feed::Ended`] when the source ends or fails.
/// A failure is reported on stderr.
pub fn spawn<A>(mut adapter: A, tx: std::sync::mpsc::Sender<Feed>) -> std::thread::JoinHandle<()>
where
    A: RuntimeAdapter + Send + 'static,
{
    std::thread::spawn(move || {
        let name = adapter.name();
        loop {
            match adapter.next_event() {
                Ok(Some(ev)) => {
                    if tx.send(Feed::Event(name, ev)).is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    eprintln!("mvmeter-agent: {name} adapter stopped: {e}");
                    break;
                }
            }
        }
        let _ = tx.send(Feed::Ended(name));
    })
}
