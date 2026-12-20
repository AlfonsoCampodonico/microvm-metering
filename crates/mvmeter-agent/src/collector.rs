//! Turns lifecycle events into closed usage intervals.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};

use crate::{
    adapter::{LifecycleEvent, LifecycleKind, SandboxMeta},
    cgroup::{self, CpuStat, IoStat, PeakReader},
    identity::Sidecar,
    net::{NetCounters, NetPaths, TapMeter},
};

/// Counters sampled at an interval boundary.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    cpu: CpuStat,
    io: IoStat,
    oom_kills: u64,
    net: NetCounters,
}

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
    overhead_cpu_millis: u64,
    overhead_mem_bytes: u64,
    mem_peak: Option<PeakReader>,
    swap_peak: Option<PeakReader>,
    /// The cgroup was fresh when this interval opened, so a lifetime peak
    /// is also this interval's peak.
    fresh_cgroup: bool,
    taps: Vec<String>,
    netns: Option<PathBuf>,
    flags: Vec<String>,
}

pub struct Collector {
    node: String,
    runtime: &'static str,
    identity_dir: Option<PathBuf>,
    net_paths: NetPaths,
    open: HashMap<String, Open>,
    /// Tap meters live for a whole run (start to stop), across pause and
    /// resume, because they hold the VM's network namespace open.
    nets: HashMap<String, TapMeter>,
    /// Sandboxes whose taps were not found at start, with the time after
    /// which [`Collector::discover_taps`] stops looking.
    tap_search: HashMap<String, u64>,
    /// Adapter-supplied metadata per running sandbox, kept from `Start` so
    /// later transitions without it (freezer, event socket) keep identity.
    metas: HashMap<String, SandboxMeta>,
    seq: u64,
}

/// How long after start to keep looking for taps the VMM opens late.
pub const TAP_SEARCH_MS: u64 = 60_000;

impl Collector {
    pub fn new(node: impl Into<String>, runtime: &'static str) -> Self {
        Self {
            node: node.into(),
            runtime,
            identity_dir: None,
            net_paths: NetPaths::default(),
            open: HashMap::new(),
            nets: HashMap::new(),
            tap_search: HashMap::new(),
            metas: HashMap::new(),
            seq: 0,
        }
    }

    pub fn with_identity_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.identity_dir = Some(dir.into());
        self
    }

    pub fn with_sys_class_net(mut self, dir: impl Into<PathBuf>) -> Self {
        self.net_paths.sys_class_net = dir.into();
        self
    }

    /// Where `/proc` is, for tap discovery. Tests point this at a fake tree.
    pub fn with_proc_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.net_paths.proc_root = dir.into();
        self
    }

    /// Look again for taps of recently started sandboxes that had none at
    /// start. Firecracker opens its taps when the guest NIC is configured,
    /// often after the cgroup is populated, and after stop the process that
    /// held them is gone; without a look in between, a run with no pause
    /// would have no network counters unless the sidecar names the taps.
    /// Call it about once a second; it gives up `TAP_SEARCH_MS` after start.
    /// Returns how many sandboxes are still being searched.
    pub fn discover_taps(&mut self, now_ms: u64) -> usize {
        let ids: Vec<(String, u64)> = self
            .tap_search
            .iter()
            .map(|(id, d)| (id.clone(), *d))
            .collect();
        for (id, deadline) in ids {
            let done = match self.open.get(&id) {
                None => true,
                Some(_) if self.nets.contains_key(&id) => true,
                Some(_) if now_ms > deadline => true,
                Some(o) => {
                    let (cg, taps, netns) = (o.cgroup.clone(), o.taps.clone(), o.netns.clone());
                    self.net_counters(&id, &cg, &taps, netns.as_deref())
                        .is_some()
                }
            };
            if done {
                self.tap_search.remove(&id);
            }
        }
        self.tap_search.len()
    }

    /// Sandboxes whose taps [`Collector::discover_taps`] is still looking for.
    pub fn searching_taps(&self) -> usize {
        self.tap_search.len()
    }

    /// Number of sandboxes with an open interval.
    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    /// Apply one event. Returns the interval it closed, if any.
    pub fn handle(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        use LifecycleKind::*;
        let closed = self.apply(ev);
        match (&ev.meta, ev.kind) {
            (_, Stop) => {
                self.metas.remove(&ev.sandbox_id);
            }
            (Some(m), _) => {
                self.metas.insert(ev.sandbox_id.clone(), (**m).clone());
            }
            (None, Start) => {
                self.metas.remove(&ev.sandbox_id);
            }
            (None, _) => {}
        }
        closed
    }

    fn apply(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        use LifecycleKind::*;
        match ev.kind {
            Start => {
                // A duplicate start closes whatever was open, so nothing is lost.
                let closed = self.close(ev);
                self.nets.remove(&ev.sandbox_id);
                self.open_new(ev, SandboxState::Running);
                if !self.nets.contains_key(&ev.sandbox_id) {
                    self.tap_search
                        .insert(ev.sandbox_id.clone(), ev.at_ms + TAP_SEARCH_MS);
                }
                closed
            }
            Pause => self.transition(ev, SandboxState::Paused),
            Resume | Restore => self.transition(ev, SandboxState::Running),
            Snapshot => self.transition(ev, SandboxState::Snapshotted),
            Stop => {
                let closed = self.close(ev);
                self.nets.remove(&ev.sandbox_id);
                self.tap_search.remove(&ev.sandbox_id);
                closed
            }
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
                    meta: None,
                })?;
                self.nets.remove(&i.sandbox_id);
                self.tap_search.remove(&i.sandbox_id);
                self.metas.remove(&i.sandbox_id);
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
        let taps = sidecar.all_taps();
        let netns = sidecar.netns.clone();
        // A missed run sits in a fresh cgroup: its baseline is zero. So
        // does a start the adapter saw from the cgroup's creation.
        let fresh_start = ev.kind == LifecycleKind::Start
            && !ev.partial_start
            && ev.meta.as_ref().is_some_and(|m| m.cgroup_fresh);
        let sample = if ev.missed_start || fresh_start {
            Sample::default()
        } else {
            self.sample(
                &ev.sandbox_id,
                &ev.cgroup_path,
                &taps,
                netns.as_deref(),
                NetCounters::default(),
            )
            .unwrap_or_default()
        };
        let known = match (&ev.meta, ev.kind) {
            (Some(m), _) => Some((**m).clone()),
            (None, LifecycleKind::Start) => None,
            (None, _) => self.metas.get(&ev.sandbox_id).cloned(),
        };
        let has_meta = known.is_some();
        let meta = known.unwrap_or_default();
        // With overhead in the picture, the cgroup limit covers workload
        // plus overhead, so it is only a fallback when there is none.
        let cgroup_ok = meta.overhead_cpu_millis == 0 && meta.overhead_mem_bytes == 0;
        let vcpus = meta
            .vcpus
            .or(sidecar.vcpus)
            .or_else(|| {
                cgroup_ok
                    .then(|| cgroup::cpu_max_vcpus(&ev.cgroup_path))
                    .flatten()
            })
            .unwrap_or(0);
        let mem_bytes = meta
            .mem_bytes
            .or(sidecar.mem_mib.map(|m| m * 1024 * 1024))
            .or_else(|| {
                cgroup_ok
                    .then(|| cgroup::memory_max_bytes(&ev.cgroup_path))
                    .flatten()
            })
            .unwrap_or(0);
        let mut flags = meta.flags.clone();
        if ev.partial_start {
            flags.push("partial_start".into());
        }
        if ev.missed_start {
            flags.push("missed_start".into());
        }
        let fresh_cgroup = ev.kind == LifecycleKind::Start && !ev.partial_start;
        self.open.insert(
            ev.sandbox_id.clone(),
            Open {
                state,
                start_ms: ev.at_ms,
                base: sample,
                last: sample,
                cgroup: ev.cgroup_path.clone(),
                identity: if has_meta {
                    meta.identity
                } else {
                    Identity {
                        tenant: sidecar.tenant,
                        session: sidecar.session,
                        task: sidecar.task,
                        labels: sidecar.labels,
                    }
                },
                vcpus,
                mem_bytes,
                overhead_cpu_millis: meta.overhead_cpu_millis,
                overhead_mem_bytes: meta.overhead_mem_bytes,
                mem_peak: PeakReader::open(&ev.cgroup_path.join("memory.peak")).ok(),
                swap_peak: PeakReader::open(&ev.cgroup_path.join("memory.swap.peak")).ok(),
                fresh_cgroup,
                taps,
                netns,
                flags,
            },
        );
    }

    fn close(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        let mut open = self.open.remove(&ev.sandbox_id)?;
        let end = match self.sample(
            &ev.sandbox_id,
            &open.cgroup,
            &open.taps,
            open.netns.as_deref(),
            open.last.net,
        ) {
            Some(s) => s,
            None => {
                open.flags.push("stats_lost".into());
                open.last
            }
        };
        let mut lifetime_peak = false;
        let mut peak = |r: &mut Option<PeakReader>| match r {
            Some(r) => {
                lifetime_peak |= !r.per_interval();
                r.read().unwrap_or(0)
            }
            None => 0,
        };
        let mem_peak = peak(&mut open.mem_peak);
        let swap_peak = peak(&mut open.swap_peak);
        if lifetime_peak && !open.fresh_cgroup {
            open.flags.push("mem_peak_lifetime".into());
        }
        let (b, e) = (open.base, end);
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
                cpu_usage_usec: e.cpu.usage_usec.saturating_sub(b.cpu.usage_usec),
                mem_alloc_bytes: open.mem_bytes,
                mem_peak_bytes: mem_peak,
                disk_bytes: 0,
                // From the host's side of the tap, rx is what the guest sent.
                net_tx_bytes: e.net.rx_bytes.saturating_sub(b.net.rx_bytes),
                net_rx_bytes: e.net.tx_bytes.saturating_sub(b.net.tx_bytes),
                cpu_user_usec: e.cpu.user_usec.saturating_sub(b.cpu.user_usec),
                cpu_system_usec: e.cpu.system_usec.saturating_sub(b.cpu.system_usec),
                cpu_throttled_usec: e.cpu.throttled_usec.saturating_sub(b.cpu.throttled_usec),
                mem_swap_peak_bytes: swap_peak,
                oom_kills: e.oom_kills.saturating_sub(b.oom_kills),
                io_read_bytes: e.io.rbytes.saturating_sub(b.io.rbytes),
                io_write_bytes: e.io.wbytes.saturating_sub(b.io.wbytes),
                io_read_ops: e.io.rios.saturating_sub(b.io.rios),
                io_write_ops: e.io.wios.saturating_sub(b.io.wios),
                net_tx_packets: e.net.rx_packets.saturating_sub(b.net.rx_packets),
                net_rx_packets: e.net.tx_packets.saturating_sub(b.net.tx_packets),
                overhead_cpu_millis: open.overhead_cpu_millis,
                overhead_mem_bytes: open.overhead_mem_bytes,
            },
            flags: open.flags,
        })
    }

    /// Read counters. `None` if the cgroup is gone. `net_fallback` stands in
    /// for tap counters that cannot be read (tap already deleted).
    fn sample(
        &mut self,
        id: &str,
        cg: &Path,
        taps: &[String],
        netns: Option<&Path>,
        net_fallback: NetCounters,
    ) -> Option<Sample> {
        let cpu = cgroup::cpu_stat(cg).ok()?;
        Some(Sample {
            cpu,
            io: cgroup::io_stat(cg),
            oom_kills: cgroup::oom_kills(cg).unwrap_or(0),
            net: self
                .net_counters(id, cg, taps, netns)
                .unwrap_or(net_fallback),
        })
    }

    /// Tap counters, resolving the meter on first use. A meter found only
    /// after the interval opened has a zero baseline, which is right for the
    /// usual fresh tap per VM.
    fn net_counters(
        &mut self,
        id: &str,
        cg: &Path,
        taps: &[String],
        netns: Option<&Path>,
    ) -> Option<NetCounters> {
        if !self.nets.contains_key(id) {
            let meter = TapMeter::resolve(&self.net_paths, cg, taps, netns)?;
            self.nets.insert(id.to_string(), meter);
        }
        self.nets.get_mut(id)?.read()
    }
}
