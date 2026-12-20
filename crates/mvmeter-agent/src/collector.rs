//! Turns lifecycle events into closed usage intervals.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};

use crate::{
    adapter::{LifecycleEvent, LifecycleKind},
    cgroup,
    identity::Sidecar,
};

/// Counters sampled at an interval boundary.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    cpu_usec: u64,
    net_tx: u64,
    net_rx: u64,
}

#[derive(Debug)]
struct Open {
    state: SandboxState,
    start_ms: u64,
    base: Sample,
    /// Last successful sample, used if the cgroup vanishes before stop.
    last: Sample,
    cgroup: PathBuf,
    identity: Identity,
    vcpus: u32,
    mem_bytes: u64,
    tap: Option<String>,
    flags: Vec<String>,
}

pub struct Collector {
    node: String,
    runtime: &'static str,
    identity_dir: Option<PathBuf>,
    sys_class_net: PathBuf,
    open: HashMap<String, Open>,
    seq: u64,
}

impl Collector {
    pub fn new(node: impl Into<String>, runtime: &'static str) -> Self {
        Self {
            node: node.into(),
            runtime,
            identity_dir: None,
            sys_class_net: PathBuf::from("/sys/class/net"),
            open: HashMap::new(),
            seq: 0,
        }
    }

    pub fn with_identity_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.identity_dir = Some(dir.into());
        self
    }

    pub fn with_sys_class_net(mut self, dir: impl Into<PathBuf>) -> Self {
        self.sys_class_net = dir.into();
        self
    }

    /// Number of sandboxes with an open interval.
    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    /// Apply one event. Returns the interval it closed, if any.
    pub fn handle(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        use LifecycleKind::*;
        match ev.kind {
            Start => {
                // A duplicate start closes whatever was open, so nothing is lost.
                let closed = self.close(ev);
                self.open_new(ev, SandboxState::Running);
                closed
            }
            Pause => self.transition(ev, SandboxState::Paused),
            Resume | Restore => self.transition(ev, SandboxState::Running),
            Snapshot => self.transition(ev, SandboxState::Snapshotted),
            Stop => self.close(ev),
        }
    }

    /// Close every open interval, e.g. on agent shutdown.
    pub fn flush(&mut self, at_ms: u64) -> Vec<UsageInterval> {
        let ids: Vec<String> = self.open.keys().cloned().collect();
        ids.into_iter()
            .filter_map(|id| {
                let cgroup = self.open[&id].cgroup.clone();
                let mut i = self.close(&LifecycleEvent {
                    sandbox_id: id,
                    kind: LifecycleKind::Stop,
                    at_ms,
                    cgroup_path: cgroup,
                    partial_start: false,
                    missed_start: false,
                })?;
                i.flags.push("agent_shutdown".into());
                Some(i)
            })
            .collect()
    }

    fn transition(&mut self, ev: &LifecycleEvent, next: SandboxState) -> Option<UsageInterval> {
        let prev = self.open.get(&ev.sandbox_id)?;
        if prev.state == next {
            return None;
        }
        let closed = self.close(ev);
        self.open_new(ev, next);
        closed
    }

    fn open_new(&mut self, ev: &LifecycleEvent, state: SandboxState) {
        let sidecar = Sidecar::load(self.identity_dir.as_deref(), &ev.sandbox_id);
        let tap = sidecar.tap.clone();
        // A missed run sits in a fresh cgroup: its baseline is zero.
        let sample = if ev.missed_start {
            Sample::default()
        } else {
            self.sample(&ev.cgroup_path, tap.as_deref())
                .unwrap_or_default()
        };
        let vcpus = sidecar
            .vcpus
            .or_else(|| cgroup::cpu_max_vcpus(&ev.cgroup_path))
            .unwrap_or(0);
        let mem_bytes = sidecar
            .mem_mib
            .map(|m| m * 1024 * 1024)
            .or_else(|| cgroup::memory_max_bytes(&ev.cgroup_path))
            .unwrap_or(0);
        let mut flags = Vec::new();
        if ev.partial_start {
            flags.push("partial_start".into());
        }
        if ev.missed_start {
            flags.push("missed_start".into());
        }
        self.open.insert(
            ev.sandbox_id.clone(),
            Open {
                state,
                start_ms: ev.at_ms,
                base: sample,
                last: sample,
                cgroup: ev.cgroup_path.clone(),
                identity: Identity {
                    tenant: sidecar.tenant,
                    session: sidecar.session,
                    task: sidecar.task,
                    labels: sidecar.labels,
                },
                vcpus,
                mem_bytes,
                tap,
                flags,
            },
        );
    }

    fn close(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        let mut open = self.open.remove(&ev.sandbox_id)?;
        let end = match self.sample(&open.cgroup, open.tap.as_deref()) {
            Some(s) => s,
            None => {
                open.flags.push("stats_lost".into());
                open.last
            }
        };
        let mem_peak = cgroup::memory_peak_bytes(&open.cgroup).unwrap_or(0);
        self.seq += 1;
        Some(UsageInterval {
            interval_id: format!("{}-{}-{}", ev.sandbox_id, open.start_ms, self.seq),
            sandbox_id: ev.sandbox_id.clone(),
            node: self.node.clone(),
            runtime: self.runtime.to_string(),
            state: open.state,
            start_ms: open.start_ms,
            end_ms: ev.at_ms.max(open.start_ms),
            identity: open.identity,
            resources: Resources {
                vcpu_alloc: open.vcpus,
                cpu_usage_usec: end.cpu_usec.saturating_sub(open.base.cpu_usec),
                mem_alloc_bytes: open.mem_bytes,
                mem_peak_bytes: mem_peak,
                disk_bytes: 0,
                // From the host's side of the tap, rx is what the guest sent.
                net_tx_bytes: end.net_rx.saturating_sub(open.base.net_rx),
                net_rx_bytes: end.net_tx.saturating_sub(open.base.net_tx),
            },
            flags: open.flags,
        })
    }

    /// Read counters. `None` if the cgroup is gone.
    fn sample(&self, cg: &Path, tap: Option<&str>) -> Option<Sample> {
        let cpu_usec = cgroup::cpu_usage_usec(cg).ok()?;
        let (net_tx, net_rx) = tap
            .and_then(|t| cgroup::netdev_bytes(&self.sys_class_net, t).ok())
            .unwrap_or((0, 0));
        Some(Sample {
            cpu_usec,
            net_tx,
            net_rx,
        })
    }
}
