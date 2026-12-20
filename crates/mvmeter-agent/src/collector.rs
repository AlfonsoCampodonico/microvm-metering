//! Turns lifecycle events into closed usage intervals.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use mvmeter_core::{idle::IdleTracker, Identity, Resources, SandboxState, UsageInterval};

use crate::{
    adapter::{LifecycleEvent, LifecycleKind, SandboxMeta},
    cgroup::{self, CpuStat, IoStat, PeakReader},
    checkpoint::{self, Carried, Counters},
    identity::Sidecar,
    net::{NetCounters, NetPaths, TapMeter},
    snapshot::Hold,
};

/// Counters sampled at an interval boundary.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    cpu: CpuStat,
    io: IoStat,
    oom_kills: u64,
    net: NetCounters,
}

impl Sample {
    fn to_counters(self) -> Counters {
        Counters {
            cpu_usage_usec: self.cpu.usage_usec,
            cpu_user_usec: self.cpu.user_usec,
            cpu_system_usec: self.cpu.system_usec,
            cpu_throttled_usec: self.cpu.throttled_usec,
            io_read_bytes: self.io.rbytes,
            io_write_bytes: self.io.wbytes,
            io_read_ops: self.io.rios,
            io_write_ops: self.io.wios,
            oom_kills: self.oom_kills,
            tap_rx_bytes: self.net.rx_bytes,
            tap_rx_packets: self.net.rx_packets,
            tap_tx_bytes: self.net.tx_bytes,
            tap_tx_packets: self.net.tx_packets,
        }
    }

    fn from_counters(c: &Counters) -> Self {
        Sample {
            cpu: CpuStat {
                usage_usec: c.cpu_usage_usec,
                user_usec: c.cpu_user_usec,
                system_usec: c.cpu_system_usec,
                throttled_usec: c.cpu_throttled_usec,
                ..Default::default()
            },
            io: IoStat {
                rbytes: c.io_read_bytes,
                wbytes: c.io_write_bytes,
                rios: c.io_read_ops,
                wios: c.io_write_ops,
            },
            oom_kills: c.oom_kills,
            net: NetCounters {
                rx_bytes: c.tap_rx_bytes,
                rx_packets: c.tap_rx_packets,
                tx_bytes: c.tap_tx_bytes,
                tx_packets: c.tap_tx_packets,
            },
        }
    }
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
    /// Idle sampler state, for running intervals with known vCPUs.
    idle: Option<IdleTracker>,
    /// Largest snapshot size on the node seen while the interval was open.
    snapshot_bytes: u64,
    /// Snapshot size in object storage when the interval opened (a change
    /// opens a new interval).
    snapshot_object_bytes: u64,
    /// The VMM is gone; the interval only meters snapshot storage, and
    /// there are no counters to read at close.
    vmm_exited: bool,
}

/// Idle sampler settings (see [`Collector::with_idle_sampler`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleSampler {
    /// Tick, milliseconds.
    pub every_ms: u64,
    /// A tick is idle under this many thousandths of the vCPUs.
    pub below_permille: u32,
    /// Interior stretches shorter than this are not recorded.
    pub min_ms: u64,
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
    /// Sandboxes that were open when the previous agent run stopped (see
    /// [`crate::checkpoint`]), waiting for their `partial_start`.
    carried: HashMap<String, Carried>,
    /// Snapshot storage each sandbox holds now (see [`crate::snapshot`]).
    holds: HashMap<String, Hold>,
    seq: u64,
    idle: Option<IdleSampler>,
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
            carried: HashMap::new(),
            holds: HashMap::new(),
            seq: 0,
            idle: None,
        }
    }

    /// Sample each running sandbox's CPU every tick and record its idle
    /// stretches on the interval. Call [`Collector::sample_idle`] about
    /// every `every_ms`.
    pub fn with_idle_sampler(mut self, s: IdleSampler) -> Self {
        self.idle = (s.every_ms > 0).then_some(s);
        self
    }

    /// Whether any open interval is being idle-sampled.
    pub fn sampling_idle(&self) -> bool {
        self.open.values().any(|o| o.idle.is_some())
    }

    /// One idle-sampler tick: read `cpu.stat` of every sampled sandbox.
    /// A cgroup that cannot be read is skipped; its next reading covers
    /// the gap.
    pub fn sample_idle(&mut self, now_ms: u64) {
        for o in self.open.values_mut() {
            if let Some(t) = o.idle.as_mut() {
                if let Ok(cpu) = cgroup::cpu_stat(&o.cgroup) {
                    t.sample(now_ms, cpu.usage_usec);
                }
            }
        }
    }

    /// Pick up where a previous run stopped: `carried` are its open
    /// sandboxes for this runtime, `seq` its last interval sequence number.
    pub fn resume(mut self, carried: Vec<Carried>, seq: u64) -> Self {
        self.seq = self.seq.max(seq);
        for c in carried {
            if let Some(h) = &c.snapshot {
                self.holds.insert(c.sandbox_id.clone(), h.clone());
            }
            self.carried.insert(c.sandbox_id.clone(), c);
        }
        self
    }

    /// Last interval sequence number used, for the checkpoint.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Carried sandboxes not yet matched to a running sandbox.
    pub fn carried_count(&self) -> usize {
        self.carried.len()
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
        // A sandbox carried over a restart keeps the adapter metadata it had,
        // unless the adapter sends fresh metadata with its partial start.
        if ev.kind == LifecycleKind::Start && ev.partial_start && ev.meta.is_none() {
            let kept = self
                .carried
                .get(&ev.sandbox_id)
                .filter(|c| c.cgroup == ev.cgroup_path)
                .and_then(|c| c.meta.clone());
            if let Some(m) = kept {
                let mut ev = ev.clone();
                ev.meta = Some(Box::new(m));
                return self.handle_event(&ev);
            }
        }
        self.handle_event(ev)
    }

    fn handle_event(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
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
                // A duplicate start closes whatever was open, so nothing is
                // lost. That includes a snapshot whose VMM had exited: a new
                // VMM under the same ID is its restore.
                let closed = self.close(ev);
                let snapshot_gap = self.carried_snapshot_gap(&ev.sandbox_id, ev.at_ms);
                // A new VMM, unless this is the agent catching up with one
                // that was already running (and not restored from a
                // snapshot while the agent was down).
                if !ev.partial_start || snapshot_gap.is_some() {
                    self.release_unwatched(&ev.sandbox_id);
                }
                self.nets.remove(&ev.sandbox_id);
                self.open_new(ev, SandboxState::Running);
                if !self.nets.contains_key(&ev.sandbox_id) {
                    self.tap_search
                        .insert(ev.sandbox_id.clone(), ev.at_ms + TAP_SEARCH_MS);
                }
                let gap = match ev.partial_start {
                    true => self.bridge_gap(ev),
                    false => {
                        // A fresh start: whatever ran under this ID before is over.
                        self.carried.remove(&ev.sandbox_id);
                        None
                    }
                };
                closed.or(snapshot_gap).or(gap)
            }
            Pause => self.transition(ev, SandboxState::Paused),
            Resume => self.transition(ev, SandboxState::Running),
            Restore => {
                self.release_unwatched(&ev.sandbox_id);
                self.transition(ev, SandboxState::Running)
            }
            Snapshot => {
                let changed = self.take_snapshot(ev);
                let id = &ev.sandbox_id;
                match self.open.get(id).map(|o| o.state) {
                    // Nothing running under this ID: a snapshot of its own
                    // (e.g. a checkpoint kept to fork from), or one reported
                    // after its VMM was gone. Metered on its own.
                    None => {
                        if self.holds.contains_key(id) {
                            let sidecar = Sidecar::load(self.identity_dir.as_deref(), id);
                            let identity = Identity {
                                tenant: sidecar.tenant,
                                session: sidecar.session,
                                task: sidecar.task,
                                labels: sidecar.labels,
                            };
                            self.open_snapshot_only(id, ev.at_ms, identity, &ev.cgroup_path);
                        }
                        None
                    }
                    // Another snapshot while snapshotted (a diff, an upload,
                    // a deleted copy): a new interval at the new size.
                    Some(SandboxState::Snapshotted) if changed => {
                        let closed = self.rollover(id, ev.at_ms);
                        if self.holds.get(id).is_some_and(Hold::is_empty) {
                            self.holds.remove(id);
                        }
                        closed
                    }
                    _ => self.transition(ev, SandboxState::Snapshotted),
                }
            }
            Stop => {
                let closed = self.close(ev);
                self.nets.remove(&ev.sandbox_id);
                self.tap_search.remove(&ev.sandbox_id);
                if let Some(i) = &closed {
                    if self
                        .holds
                        .get(&ev.sandbox_id)
                        .is_some_and(|h| !h.is_empty())
                    {
                        // The VMM is gone but its snapshot is not.
                        self.open_snapshot_only(
                            &ev.sandbox_id,
                            ev.at_ms,
                            i.identity.clone(),
                            &ev.cgroup_path,
                        );
                    }
                }
                closed
            }
            Discard => {
                // All of it, on the node and in object storage.
                let held = self.holds.remove(&ev.sandbox_id).is_some();
                match self.open.get(&ev.sandbox_id) {
                    Some(o) if o.vmm_exited => self.close(ev),
                    Some(_) if held => self.rollover(&ev.sandbox_id, ev.at_ms),
                    _ => None,
                }
            }
        }
    }

    /// Record the snapshot `ev` reports (event fields plus the sidecar's
    /// `snapshot_paths`). Returns whether the sandbox now holds a different
    /// amount of snapshot storage than its open interval was opened with.
    fn take_snapshot(&mut self, ev: &LifecycleEvent) -> bool {
        let mut r = ev.snapshot.clone().unwrap_or_default();
        let sidecar = Sidecar::load(self.identity_dir.as_deref(), &ev.sandbox_id);
        r.paths.extend(sidecar.snapshot_paths);
        if r.is_empty() {
            return false;
        }
        let h = self.holds.entry(ev.sandbox_id.clone()).or_default();
        h.add(&r);
        h.refresh();
        let sizes = h.sizes();
        if h.is_empty() && !self.open.contains_key(&ev.sandbox_id) {
            self.holds.remove(&ev.sandbox_id);
        }
        self.open
            .get(&ev.sandbox_id)
            .is_some_and(|o| sizes != (o.snapshot_bytes, o.snapshot_object_bytes))
    }

    /// A restore or a new VMM consumes the uploaded copy of a snapshot.
    /// Files on the node are held until they are deleted.
    fn release_unwatched(&mut self, id: &str) {
        if let Some(h) = self.holds.get_mut(id) {
            h.release_object();
            if h.is_empty() {
                self.holds.remove(id);
            }
        }
    }

    /// Open an interval that meters only the snapshot of a sandbox whose
    /// VMM has exited.
    fn open_snapshot_only(&mut self, id: &str, at_ms: u64, identity: Identity, cgroup: &Path) {
        let (bytes, object_bytes) = self.holds.get(id).map_or((0, 0), Hold::sizes);
        self.open.insert(
            id.to_string(),
            Open {
                state: SandboxState::Snapshotted,
                start_ms: at_ms,
                base: Sample::default(),
                last: Sample::default(),
                cgroup: cgroup.to_path_buf(),
                identity,
                vcpus: 0,
                mem_bytes: 0,
                overhead_cpu_millis: 0,
                overhead_mem_bytes: 0,
                mem_peak: None,
                swap_peak: None,
                fresh_cgroup: false,
                taps: vec![],
                netns: None,
                flags: vec!["vmm_exited".into()],
                idle: None,
                snapshot_bytes: bytes,
                snapshot_object_bytes: object_bytes,
                vmm_exited: true,
            },
        );
    }

    /// Close the open interval of `id` at `at_ms` and open the next one in
    /// the same state, e.g. because its snapshot storage changed.
    fn rollover(&mut self, id: &str, at_ms: u64) -> Option<UsageInterval> {
        let o = self.open.get(id)?;
        let (state, cgroup, exited) = (o.state, o.cgroup.clone(), o.vmm_exited);
        let identity = o.identity.clone();
        let ev = LifecycleEvent {
            sandbox_id: id.to_string(),
            kind: LifecycleKind::Resume,
            at_ms,
            cgroup_path: cgroup.clone(),
            partial_start: false,
            missed_start: false,
            meta: None,
            snapshot: None,
        };
        let closed = self.close(&ev);
        match exited {
            true if self.holds.get(id).is_some_and(|h| !h.is_empty()) => {
                self.open_snapshot_only(id, at_ms, identity, &cgroup)
            }
            true => {}
            false => self.open_new(&ev, state),
        }
        closed
    }

    /// Whether any sandbox holds a snapshot the agent watches on disk, so
    /// [`Collector::check_snapshots`] should be called now and then.
    pub fn watching_snapshots(&self) -> bool {
        self.holds.values().any(Hold::watched)
    }

    /// Measure watched snapshots again. Once a snapshot's files are all
    /// gone they stop counting: the open interval rolls over to one without
    /// them, or closes if it metered only the snapshot and nothing of it is
    /// left in object storage. Call it every
    /// few seconds to a minute; deletion is seen that late at most.
    pub fn check_snapshots(&mut self, now_ms: u64) -> Vec<UsageInterval> {
        let mut ids: Vec<String> = self
            .holds
            .iter()
            .filter(|(_, h)| h.watched())
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        let mut out = Vec::new();
        for id in ids {
            let h = self.holds.get_mut(&id).expect("listed");
            let alive = h.refresh();
            let (bytes, watched) = (h.bytes, h.watched());
            if watched {
                if let Some(o) = self.open.get_mut(&id) {
                    o.snapshot_bytes = o.snapshot_bytes.max(bytes);
                }
                continue;
            }
            // The files on the node are gone: from now on only what is in
            // object storage (if anything) is paid for.
            if !alive {
                self.holds.remove(&id);
            }
            out.extend(self.rollover(&id, now_ms));
        }
        out
    }

    /// If `id` was carried over a restart with only its snapshot being
    /// metered, emit the snapshot's interval for the time the agent was
    /// down, up to `end_ms`.
    fn carried_snapshot_gap(&mut self, id: &str, end_ms: u64) -> Option<UsageInterval> {
        if !self.carried.get(id).is_some_and(|c| c.vmm_exited) {
            return None;
        }
        let c = self.carried.remove(id).expect("checked");
        let end = Sample::from_counters(&c.counters);
        Some(self.gap_interval(c, end, end_ms, "agent_restart"))
    }

    /// Close every open interval, e.g. on agent shutdown.
    pub fn flush(&mut self, at_ms: u64) -> Vec<UsageInterval> {
        self.shutdown(at_ms).0
    }

    /// Close every open interval at `at_ms` (flagged `agent_shutdown`) and
    /// return, with them, what the next run needs to meter the gap: one
    /// [`Carried`] per sandbox whose counters could still be read, plus any
    /// carried sandboxes this run never matched.
    pub fn shutdown(&mut self, at_ms: u64) -> (Vec<UsageInterval>, Vec<Carried>) {
        let mut ids: Vec<String> = self.open.keys().cloned().collect();
        ids.sort();
        let mut closed = Vec::new();
        let mut carry = Vec::new();
        for id in ids {
            let cgroup = self.open[&id].cgroup.clone();
            let ev = LifecycleEvent {
                sandbox_id: id.clone(),
                kind: LifecycleKind::Stop,
                at_ms,
                cgroup_path: cgroup,
                partial_start: false,
                missed_start: false,
                meta: None,
                snapshot: None,
            };
            let Some((mut i, c)) = self.close_full(&ev) else {
                continue;
            };
            self.nets.remove(&id);
            self.tap_search.remove(&id);
            self.metas.remove(&id);
            i.flags.push("agent_shutdown".into());
            closed.push(i);
            carry.extend(c);
        }
        carry.extend(self.carried.drain().map(|(_, c)| c));
        (closed, carry)
    }

    /// Emit the interval for the time the agent was down, if `ev` (a
    /// `partial_start`, already opened) is a sandbox the previous run was
    /// metering and its cgroup is the same one.
    fn bridge_gap(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        let c = self.carried.remove(&ev.sandbox_id)?;
        let open = self.open.get_mut(&ev.sandbox_id)?;
        let same_cgroup = c.cgroup == open.cgroup
            && (c.cgroup_ino.is_none() || c.cgroup_ino == checkpoint::inode(&open.cgroup));
        let monotonic = open.base.cpu.usage_usec >= c.counters.cpu_usage_usec;
        if !same_cgroup || !monotonic || ev.at_ms < c.at_ms {
            eprintln!(
                "mvmeter-agent: {}: not the sandbox metered before the restart; gap not metered",
                ev.sandbox_id
            );
            return None;
        }
        // The gap is metered, so the new interval's start is continuous.
        open.flags.retain(|f| f != "partial_start");
        let end = open.base;
        Some(self.gap_interval(c, end, ev.at_ms, "agent_restart"))
    }

    /// Settle carried sandboxes no adapter reported as running: call it
    /// once the adapters' startup scans have been delivered. Ones still
    /// running stay carried for a late `partial_start` (or the next
    /// checkpoint). A sandbox whose cgroup is still there but empty stopped
    /// while the agent was down: it
    /// gets a zero-length interval (stop time unknown) with the CPU, IO and
    /// network it used after the last run stopped, flagged `missed_stop`.
    pub fn settle_carried(&mut self) -> Vec<UsageInterval> {
        let mut out = Vec::new();
        let mut ids: Vec<String> = self.carried.keys().cloned().collect();
        ids.sort();
        for id in ids {
            if self.carried[&id].vmm_exited {
                // Only a snapshot: meter the gap, and go on metering it
                // while it is still there.
                let now = crate::now_ms();
                let identity = self.carried[&id].identity.clone();
                let cgroup = self.carried[&id].cgroup.clone();
                out.extend(self.carried_snapshot_gap(&id, now));
                let alive = self.holds.get_mut(&id).map(Hold::refresh);
                match alive {
                    Some(true) => self.open_snapshot_only(&id, now, identity, &cgroup),
                    _ => {
                        self.holds.remove(&id);
                    }
                }
                continue;
            }
            let c = &self.carried[&id];
            let same = c.cgroup_ino.is_none() || c.cgroup_ino == checkpoint::inode(&c.cgroup);
            let populated = cgroup::populated(&c.cgroup).ok();
            if same && populated == Some(true) {
                // Still running: an adapter that reports late (e.g. one
                // waiting on orchestrator metadata) will still match it.
                continue;
            }
            let c = self.carried.remove(&id).expect("listed");
            let stopped = populated == Some(false);
            let end = match (same && stopped, cgroup::cpu_stat(&c.cgroup)) {
                (true, Ok(cpu)) if cpu.usage_usec >= c.counters.cpu_usage_usec => {
                    let mut end = Sample::from_counters(&c.counters);
                    end.cpu = cpu;
                    end.io = cgroup::io_stat(&c.cgroup);
                    end.oom_kills = cgroup::oom_kills(&c.cgroup).unwrap_or(end.oom_kills);
                    // The tap is gone with the VMM; its last counters are ours.
                    end
                }
                _ => {
                    eprintln!(
                        "mvmeter-agent: {id}: carried from the last run but not found running or \
                         stopped in the same cgroup; the time since the last run stopped is not metered"
                    );
                    continue;
                }
            };
            let at = c.at_ms;
            let mut i = self.gap_interval(c, end, at, "agent_restart");
            i.flags.push("missed_stop".into());
            out.push(i);
        }
        out
    }

    fn gap_interval(&mut self, c: Carried, end: Sample, end_ms: u64, flag: &str) -> UsageInterval {
        let b = Sample::from_counters(&c.counters);
        let (snapshot_bytes, snapshot_object_bytes) =
            c.snapshot.as_ref().map_or((0, 0), Hold::sizes);
        let mut flags = vec![flag.to_string()];
        if c.vmm_exited {
            flags.push("vmm_exited".into());
        }
        self.seq += 1;
        UsageInterval {
            interval_id: format!("{}-{}-{}", c.sandbox_id, c.at_ms, self.seq),
            sandbox_id: c.sandbox_id,
            node: self.node.clone(),
            runtime: self.runtime.to_string(),
            state: c.state,
            start_ms: c.at_ms,
            end_ms: end_ms.max(c.at_ms),
            identity: c.identity,
            // Peaks are not known for the gap and stay zero.
            resources: Resources {
                vcpu_alloc: c.vcpus,
                mem_alloc_bytes: c.mem_bytes,
                overhead_cpu_millis: c.overhead_cpu_millis,
                overhead_mem_bytes: c.overhead_mem_bytes,
                snapshot_bytes,
                snapshot_object_bytes,
                ..deltas(&b, &end)
            },
            flags,
        }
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
        let (snapshot_bytes, snapshot_object_bytes) =
            self.holds.get(&ev.sandbox_id).map_or((0, 0), Hold::sizes);
        if state == SandboxState::Snapshotted && snapshot_bytes + snapshot_object_bytes == 0 {
            // Nobody said where the snapshot is or how big: unpriced.
            flags.push("snapshot_size_unknown".into());
        }
        let fresh_cgroup = ev.kind == LifecycleKind::Start && !ev.partial_start;
        let idle = match (self.idle, state) {
            (Some(s), SandboxState::Running) => IdleTracker::new(
                vcpus,
                s.below_permille,
                s.every_ms,
                ev.at_ms,
                sample.cpu.usage_usec,
            )
            .map(|t| t.with_min_ms(s.min_ms)),
            _ => None,
        };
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
                idle,
                snapshot_bytes,
                snapshot_object_bytes,
                vmm_exited: false,
            },
        );
    }

    fn close(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        self.close_full(ev).map(|(i, _)| i)
    }

    /// Close the open interval; also returns what a restart needs to carry
    /// on from its end counters, unless they could not be read.
    fn close_full(&mut self, ev: &LifecycleEvent) -> Option<(UsageInterval, Option<Carried>)> {
        let mut open = self.open.remove(&ev.sandbox_id)?;
        let mut fresh = true;
        let end = match open.vmm_exited {
            true => Some(open.last),
            false => self.sample(
                &ev.sandbox_id,
                &open.cgroup,
                &open.taps,
                open.netns.as_deref(),
                open.last.net,
            ),
        };
        let end = match end {
            Some(s) => s,
            None => {
                open.flags.push("stats_lost".into());
                fresh = false;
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
        // A lost final reading would misplace the last stretch: drop it.
        let idle = open
            .idle
            .take()
            .filter(|_| fresh)
            .map(|t| t.finish(ev.at_ms.max(open.start_ms), end.cpu.usage_usec));
        let carry = fresh.then(|| Carried {
            runtime: self.runtime.to_string(),
            sandbox_id: ev.sandbox_id.clone(),
            state: open.state,
            at_ms: ev.at_ms.max(open.start_ms),
            cgroup: open.cgroup.clone(),
            cgroup_ino: checkpoint::inode(&open.cgroup),
            counters: end.to_counters(),
            identity: open.identity.clone(),
            vcpus: open.vcpus,
            mem_bytes: open.mem_bytes,
            taps: open.taps.clone(),
            netns: open.netns.clone(),
            overhead_cpu_millis: open.overhead_cpu_millis,
            overhead_mem_bytes: open.overhead_mem_bytes,
            meta: self.metas.get(&ev.sandbox_id).cloned(),
            snapshot: self.holds.get(&ev.sandbox_id).cloned(),
            vmm_exited: open.vmm_exited,
        });
        let (snapshot_bytes, snapshot_object_bytes) =
            (open.snapshot_bytes, open.snapshot_object_bytes);
        self.seq += 1;
        let interval = UsageInterval {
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
                mem_alloc_bytes: open.mem_bytes,
                mem_peak_bytes: mem_peak,
                mem_swap_peak_bytes: swap_peak,
                overhead_cpu_millis: open.overhead_cpu_millis,
                overhead_mem_bytes: open.overhead_mem_bytes,
                idle,
                snapshot_bytes,
                snapshot_object_bytes,
                ..deltas(&open.base, &end)
            },
            flags: open.flags,
        };
        Some((interval, carry))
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

/// Counter deltas between two samples; allocation and peaks are left zero.
fn deltas(b: &Sample, e: &Sample) -> Resources {
    Resources {
        cpu_usage_usec: e.cpu.usage_usec.saturating_sub(b.cpu.usage_usec),
        // From the host's side of the tap, rx is what the guest sent.
        net_tx_bytes: e.net.rx_bytes.saturating_sub(b.net.rx_bytes),
        net_rx_bytes: e.net.tx_bytes.saturating_sub(b.net.tx_bytes),
        cpu_user_usec: e.cpu.user_usec.saturating_sub(b.cpu.user_usec),
        cpu_system_usec: e.cpu.system_usec.saturating_sub(b.cpu.system_usec),
        cpu_throttled_usec: e.cpu.throttled_usec.saturating_sub(b.cpu.throttled_usec),
        oom_kills: e.oom_kills.saturating_sub(b.oom_kills),
        io_read_bytes: e.io.rbytes.saturating_sub(b.io.rbytes),
        io_write_bytes: e.io.wbytes.saturating_sub(b.io.wbytes),
        io_read_ops: e.io.rios.saturating_sub(b.io.rios),
        io_write_ops: e.io.wios.saturating_sub(b.io.wios),
        net_tx_packets: e.net.rx_packets.saturating_sub(b.net.rx_packets),
        net_rx_packets: e.net.tx_packets.saturating_sub(b.net.tx_packets),
        ..Default::default()
    }
}
