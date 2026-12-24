//! Turns lifecycle events into closed usage intervals.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use mvmeter_core::{idle::IdleTracker, Identity, Resources, SandboxState, UsageInterval};

use crate::{
    adapter::{LifecycleEvent, LifecycleKind, SandboxMeta},
    cgroup::{self, CpuStat, IoStat, PeakReader},
    checkpoint::{self, Carried, Counters, Seen},
    identity::Sidecar,
    net::{NetCounters, NetPaths, TapMeter},
    snapshot::{Hold, Measurer},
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
    /// When `last` was taken.
    seen_ms: u64,
    /// Memory peak at `seen_ms`.
    seen_peak: u64,
    /// See [`UsageInterval::run_start_ms`].
    run_start_ms: Option<u64>,
    cgroup: PathBuf,
    cgroup_ino: Option<u64>,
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

impl Open {
    /// Whether there are counters to split the interval at, if it needs any.
    fn can_split(&self) -> bool {
        self.vmm_exited || cgroup::cpu_stat(&self.cgroup).is_ok()
    }
}

/// Whether a snapshot's size on the node changed enough (10% and 1 MiB) for
/// a new interval. Less is billed at the largest size until the next one.
fn resized(from: u64, to: u64) -> bool {
    let by = from.abs_diff(to);
    from > 0 && to > 0 && by >= 1 << 20 && by >= from.max(to) / 10
}

/// Whether a paused VM that used this much between two readings must have
/// run: a second of user time, and 1% of the wall time. Guest code is user
/// time; what a VMM does for a paused guest, like writing its memory to a
/// snapshot, is nearly all system time.
fn guest_ran(b: &Sample, e: &Sample, wall_ms: u64) -> bool {
    let user = e.cpu.user_usec.saturating_sub(b.cpu.user_usec);
    user >= 1_000_000 && user >= wall_ms * 10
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
    /// Measures snapshots that take too long to measure on this thread.
    measurer: Measurer,
    slow_snapshots: HashSet<String>,
    /// Last sidecar read per sandbox, for when the file is removed before
    /// the sandbox stops.
    sidecars: HashMap<String, Sidecar>,
    /// Intervals an event closed besides the one it returned.
    extra: Vec<UsageInterval>,
    seq: u64,
    idle: Option<IdleSampler>,
}

/// How long one call may spend measuring snapshot files before it leaves
/// the rest to a background thread.
const SNAPSHOT_BUDGET: Duration = Duration::from_millis(100);

/// Whether an interval lacks an allocation its state is priced by.
fn alloc_unknown(state: SandboxState, vcpus: u32, mem_bytes: u64) -> bool {
    match state {
        SandboxState::Running => vcpus == 0 || mem_bytes == 0,
        SandboxState::Paused => mem_bytes == 0,
        SandboxState::Snapshotted => false,
    }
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
            measurer: Measurer::default(),
            slow_snapshots: HashSet::new(),
            sidecars: HashMap::new(),
            extra: Vec::new(),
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

    /// Whether the sandbox is open and not running: a state its cgroup does
    /// not show, so only the checkpoint can tell the next run.
    pub fn open_not_running(&self, id: &str) -> bool {
        self.open
            .get(id)
            .is_some_and(|o| o.state != SandboxState::Running)
    }

    /// Intervals the last events closed on top of the ones
    /// [`Collector::handle`] returned (it returns the first of each event).
    pub fn take_extra(&mut self) -> Vec<UsageInterval> {
        std::mem::take(&mut self.extra)
    }

    /// Apply one event. Returns the interval it closed, if any; see also
    /// [`Collector::take_extra`].
    pub fn handle(&mut self, ev: &LifecycleEvent) -> Option<UsageInterval> {
        // An event dated before the open interval began (clock step, late
        // notification) happens at that start: intervals must not overlap.
        let start = self.open.get(&ev.sandbox_id).map(|o| o.start_ms);
        if let Some(start) = start.filter(|s| *s > ev.at_ms) {
            let mut ev = ev.clone();
            ev.at_ms = start;
            return self.handle(&ev);
        }
        if ev.kind == LifecycleKind::Start && ev.partial_start {
            self.recall_sidecar(ev);
        }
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
                self.sidecars.remove(&ev.sandbox_id);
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
                let new_vmm =
                    !ev.partial_start || snapshot_gap.is_some() || self.replaced_while_down(ev);
                // A new VMM, unless this is the agent catching up with one
                // that was already running (and not started or restored
                // from a snapshot while the agent was down).
                if new_vmm {
                    self.release_unwatched(&ev.sandbox_id);
                }
                self.nets.remove(&ev.sandbox_id);
                self.open_new(ev, SandboxState::Running);
                if !self.nets.contains_key(&ev.sandbox_id) {
                    self.tap_search
                        .insert(ev.sandbox_id.clone(), ev.at_ms + TAP_SEARCH_MS);
                }
                let gap = match (self.carried.remove(&ev.sandbox_id), ev.partial_start) {
                    (Some(c), true) => self.bridge_gap(c, ev),
                    // A fresh start: whatever ran under this ID before is over.
                    (Some(c), false) => self.salvage(c),
                    (None, _) => None,
                };
                let mut all = [closed, snapshot_gap, gap].into_iter().flatten();
                let first = all.next();
                self.extra.extend(all);
                first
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
                // A size in object storage and nothing else is a report on
                // a snapshot taken earlier (uploaded, or that copy deleted)
                // if the VM runs, since a running VM can't be snapshotted.
                // A size of 0 never says that one was taken.
                let report = ev
                    .snapshot
                    .as_ref()
                    .filter(|s| s.paths.is_empty())
                    .and_then(|s| s.bytes);
                match self.open.get(id).map(|o| o.state) {
                    // Nothing running under this ID: a snapshot of its own
                    // (e.g. a checkpoint kept to fork from), or one reported
                    // after its VMM was gone. Metered on its own.
                    None => {
                        if self.holds.contains_key(id) {
                            let identity = self.sidecar(id, false).identity();
                            self.open_snapshot_only(id, ev.at_ms, identity, &ev.cgroup_path, None);
                        }
                        None
                    }
                    // Another snapshot while snapshotted (a diff, an upload,
                    // a deleted copy), or only news of one: a new interval
                    // at the new size, in the same state.
                    Some(state)
                        if state == SandboxState::Snapshotted && changed
                            || state == SandboxState::Running && report.is_some()
                            || report == Some(0) =>
                    {
                        if !changed {
                            return None;
                        }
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
                            (i.state == SandboxState::Snapshotted).then(|| i.run_start()),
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
        r.paths
            .extend(self.sidecar(&ev.sandbox_id, false).snapshot_paths);
        if r.is_empty() {
            return false;
        }
        self.holds.entry(ev.sandbox_id.clone()).or_default().add(&r);
        self.measure(&ev.sandbox_id, Instant::now() + SNAPSHOT_BUDGET);
        let h = &self.holds[&ev.sandbox_id];
        let sizes = h.sizes();
        if h.is_empty() && !self.open.contains_key(&ev.sandbox_id) {
            self.holds.remove(&ev.sandbox_id);
        }
        self.open
            .get(&ev.sandbox_id)
            .is_some_and(|o| sizes != (o.snapshot_bytes, o.snapshot_object_bytes))
    }

    /// Measure the snapshot files of `id` until `deadline`. A walk that does
    /// not finish goes on in the background, and the last known size stands
    /// until it is done. Returns whether anything is still held.
    fn measure(&mut self, id: &str, deadline: Instant) -> bool {
        let Some(h) = self.holds.get_mut(id) else {
            return false;
        };
        if !self.slow_snapshots.contains(id) {
            if let Some(alive) = h.refresh_by(deadline) {
                return alive;
            }
            self.slow_snapshots.insert(id.to_string());
        }
        self.measurer.start(id, &h.paths);
        true
    }

    /// Snapshot sizes being worked out in the background: call
    /// [`Collector::check_snapshots`] about once a second meanwhile.
    pub fn measuring_snapshots(&self) -> bool {
        self.measurer.busy()
    }

    /// The sandbox's sidecar. When its file is gone or unreadable, a running
    /// sandbox keeps the one it had.
    fn sidecar(&mut self, id: &str, fresh_start: bool) -> Sidecar {
        match Sidecar::read(self.identity_dir.as_deref(), id) {
            Some(s) => {
                self.sidecars.insert(id.to_string(), s.clone());
                s
            }
            None if fresh_start => {
                self.sidecars.remove(id);
                Sidecar::default()
            }
            None => self.sidecars.get(id).cloned().unwrap_or_default(),
        }
    }

    /// Before a partial start of a carried sandbox whose sidecar was removed
    /// meanwhile: what the last run knew stands in for it.
    fn recall_sidecar(&mut self, ev: &LifecycleEvent) {
        let id = &ev.sandbox_id;
        let Some(c) = self.carried.get(id) else {
            return;
        };
        if c.cgroup != ev.cgroup_path || !c.same_cgroup() || self.sidecars.contains_key(id) {
            return;
        }
        const MIB: u64 = 1024 * 1024;
        let s = Sidecar {
            tenant: c.identity.tenant.clone(),
            session: c.identity.session.clone(),
            task: c.identity.task.clone(),
            labels: c.identity.labels.clone(),
            vcpus: Some(c.vcpus).filter(|v| *v > 0),
            mem_mib: Some(c.mem_bytes / MIB).filter(|m| *m > 0 && c.mem_bytes % MIB == 0),
            taps: c.taps.clone(),
            netns: c.netns.clone(),
            ..Default::default()
        };
        self.sidecars.insert(id.clone(), s);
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
    fn open_snapshot_only(
        &mut self,
        id: &str,
        at_ms: u64,
        identity: Identity,
        cgroup: &Path,
        run_start_ms: Option<u64>,
    ) {
        let (bytes, object_bytes) = self.holds.get(id).map_or((0, 0), Hold::sizes);
        let mut flags = vec!["vmm_exited".to_string()];
        if bytes + object_bytes == 0 {
            flags.push("snapshot_size_unknown".into());
        }
        self.open.insert(
            id.to_string(),
            Open {
                state: SandboxState::Snapshotted,
                start_ms: at_ms,
                base: Sample::default(),
                last: Sample::default(),
                seen_ms: at_ms,
                seen_peak: 0,
                run_start_ms,
                cgroup: cgroup.to_path_buf(),
                cgroup_ino: None,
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
                flags,
                idle: None,
                snapshot_bytes: bytes,
                snapshot_object_bytes: object_bytes,
                vmm_exited: true,
            },
        );
    }

    /// Close the open interval of `id` at `at_ms` and open the next one in
    /// the same state, e.g. because its snapshot storage changed. The next
    /// one is marked as the same stretch (`run_start_ms`).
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
            counted: None,
        };
        let run_start = Some(o.run_start_ms.unwrap_or(o.start_ms));
        let closed = self.close(&ev);
        match exited {
            true if self.holds.get(id).is_some_and(|h| !h.is_empty()) => {
                self.open_snapshot_only(id, at_ms, identity, &cgroup, run_start)
            }
            true => {}
            false => {
                self.open_new(&ev, state);
                if let Some(o) = self.open.get_mut(id) {
                    o.run_start_ms = run_start;
                }
            }
        }
        closed
    }

    /// Close and reopen every interval open for `every_ms` or longer, so the
    /// ledger shows what a long-lived sandbox costs before it stops.
    pub fn roll_over(&mut self, now_ms: u64, every_ms: u64) -> Vec<UsageInterval> {
        let mut ids: Vec<String> = self
            .open
            .iter()
            .filter(|(_, o)| now_ms.saturating_sub(o.start_ms) >= every_ms)
            // Without counters there is nothing to split; its stop is near.
            .filter(|(_, o)| o.can_split())
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids.iter()
            .filter_map(|id| self.rollover(id, now_ms))
            .collect()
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
        for (id, paths, bytes) in self.measurer.done() {
            if let Some(h) = self.holds.get_mut(&id).filter(|h| h.paths == paths) {
                h.set_measured(bytes);
            }
        }
        // One budget for all of them, so many snapshots can't stall events.
        let deadline = Instant::now() + SNAPSHOT_BUDGET;
        let mut out = Vec::new();
        for id in ids {
            // Gone already means the background walk found nothing.
            let alive = match self.holds[&id].watched() {
                true => self.measure(&id, deadline),
                false => !self.holds[&id].is_empty(),
            };
            let (bytes, watched) = (self.holds[&id].bytes, self.holds[&id].watched());
            if watched {
                if let Some(o) = self.open.get_mut(&id) {
                    if resized(o.snapshot_bytes, bytes) && o.can_split() {
                        out.extend(self.rollover(&id, now_ms));
                        continue;
                    }
                    o.snapshot_bytes = o.snapshot_bytes.max(bytes);
                    if o.snapshot_bytes > 0 {
                        o.flags.retain(|f| f != "snapshot_size_unknown");
                    }
                }
                continue;
            }
            // The files on the node are gone: from now on only what is in
            // object storage (if anything) is paid for.
            self.slow_snapshots.remove(&id);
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

    /// Read the counters of every open sandbox, so that what is known about
    /// it is recent if its cgroup vanishes or the agent dies.
    pub fn refresh(&mut self, now_ms: u64) {
        let ids: Vec<String> = self
            .open
            .iter()
            .filter(|(_, o)| !o.vmm_exited)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let o = &self.open[&id];
            let (cg, taps, netns, net) = (
                o.cgroup.clone(),
                o.taps.clone(),
                o.netns.clone(),
                o.last.net,
            );
            if let Some(s) = self.sample(&id, &cg, &taps, netns.as_deref(), net) {
                let o = self.open.get_mut(&id).expect("listed");
                o.last = s;
                o.seen_ms = now_ms.max(o.start_ms);
                if let Some(p) = o.mem_peak.as_mut().and_then(|r| r.read().ok()) {
                    o.seen_peak = p;
                }
            }
        }
    }

    /// What the next run needs if this one dies now: every open interval
    /// from its start, as of the last [`Collector::refresh`], plus carried
    /// sandboxes not matched yet.
    pub fn carry(&self) -> Vec<Carried> {
        let mut out: Vec<Carried> = self
            .open
            .iter()
            .map(|(id, o)| Carried {
                seen: Some(Seen {
                    at_ms: o.seen_ms,
                    counters: o.last.to_counters(),
                    mem_peak_bytes: o.seen_peak,
                }),
                ..self.carried_entry(id, o, o.start_ms, &o.base, o.run_start_ms)
            })
            .chain(self.carried.values().cloned())
            .collect();
        out.sort_by(|a, b| a.sandbox_id.cmp(&b.sandbox_id));
        out
    }

    fn carried_entry(
        &self,
        id: &str,
        o: &Open,
        at_ms: u64,
        counters: &Sample,
        run_start_ms: Option<u64>,
    ) -> Carried {
        Carried {
            runtime: self.runtime.to_string(),
            sandbox_id: id.to_string(),
            state: o.state,
            at_ms,
            cgroup: o.cgroup.clone(),
            cgroup_ino: o.cgroup_ino,
            counters: counters.to_counters(),
            identity: o.identity.clone(),
            vcpus: o.vcpus,
            mem_bytes: o.mem_bytes,
            taps: o.taps.clone(),
            netns: o.netns.clone(),
            overhead_cpu_millis: o.overhead_cpu_millis,
            overhead_mem_bytes: o.overhead_mem_bytes,
            meta: self.metas.get(id).cloned(),
            snapshot: self.holds.get(id).cloned(),
            vmm_exited: o.vmm_exited,
            frozen: o.state == SandboxState::Paused && cgroup::frozen(&o.cgroup).unwrap_or(false),
            run_start_ms,
            seen: None,
        }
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
                counted: None,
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

    /// Whether `ev`, a VMM found running at startup, is not the one the
    /// previous run was metering under the same ID.
    fn replaced_while_down(&self, ev: &LifecycleEvent) -> bool {
        self.carried.get(&ev.sandbox_id).is_some_and(|c| {
            c.cgroup != ev.cgroup_path
                || !c.same_cgroup()
                || cgroup::cpu_usage_usec(&ev.cgroup_path)
                    .is_ok_and(|u| u < c.counters.cpu_usage_usec)
        })
    }

    /// Emit the interval for the time the agent was down, if `ev` (a
    /// `partial_start`, already opened) is the sandbox `c` the previous run
    /// was metering and its cgroup is the same one. The new interval then
    /// goes on in the state the sandbox was in.
    fn bridge_gap(&mut self, c: Carried, ev: &LifecycleEvent) -> Option<UsageInterval> {
        let open = self.open.get_mut(&ev.sandbox_id)?;
        let same_cgroup = c.cgroup == open.cgroup && c.same_cgroup();
        let monotonic = open.base.cpu.usage_usec >= c.counters.cpu_usage_usec;
        if !same_cgroup || !monotonic || ev.at_ms < c.at_ms {
            eprintln!(
                "mvmeter-agent: {}: not the sandbox metered before the restart; gap not metered",
                ev.sandbox_id
            );
            return self.salvage(c);
        }
        // The gap is metered, so the new interval's start is continuous.
        open.flags.retain(|f| f != "partial_start");
        // The cgroup can't tell that a VM is paused, unless its freezer was
        // used. Cloud Hypervisor's own event log says it, in the next event.
        let thawed = c.frozen && !cgroup::frozen(&open.cgroup).unwrap_or(true);
        let has_log = self.runtime == "cloud-hypervisor";
        // Resumed over the API with nobody listening. When is unknown, so
        // the gap stays in the state it was last seen in, and says so.
        let missed_resume = c.state != SandboxState::Running
            && !thawed
            && !has_log
            && guest_ran(
                &Sample::from_counters(&c.counters),
                &open.base,
                ev.at_ms - c.at_ms,
            );
        if c.state != SandboxState::Running && !thawed && !has_log && !missed_resume {
            open.state = c.state;
            open.idle = None;
            if c.state == SandboxState::Snapshotted
                && open.snapshot_bytes + open.snapshot_object_bytes == 0
            {
                open.flags.push("snapshot_size_unknown".into());
            }
            open.flags.retain(|f| f != "alloc_unknown");
            if alloc_unknown(open.state, open.vcpus, open.mem_bytes) {
                open.flags.push("alloc_unknown".into());
            }
        }
        let end = open.base;
        let next = open.state;
        let mut gap = self.gap_interval(c, end, ev.at_ms, "agent_restart");
        if missed_resume {
            gap.flags.push("missed_resume".into());
        }
        if next == gap.state {
            if let Some(o) = self.open.get_mut(&ev.sandbox_id) {
                o.run_start_ms = Some(gap.run_start());
            }
        }
        Some(gap)
    }

    /// What can still be metered of a carried sandbox that is over: up to
    /// its stop if its cgroup is still there and empty (the stop time is
    /// unknown, its counters are complete), else up to when the last run
    /// last looked. `None` if that is nothing.
    fn salvage(&mut self, c: Carried) -> Option<UsageInterval> {
        let last = Sample::from_counters(&c.seen.map_or(c.counters, |s| s.counters));
        let at = c.seen.map_or(c.at_ms, |s| s.at_ms);
        let stopped = c.same_cgroup() && cgroup::populated(&c.cgroup).ok() == Some(false);
        let final_cpu = cgroup::cpu_stat(&c.cgroup)
            .ok()
            .filter(|cpu| stopped && cpu.usage_usec >= last.cpu.usage_usec);
        let complete = final_cpu.is_some();
        let end = match final_cpu {
            Some(cpu) => Sample {
                cpu,
                io: cgroup::io_stat(&c.cgroup),
                oom_kills: cgroup::oom_kills(&c.cgroup).unwrap_or(last.oom_kills),
                // The tap is gone with the VMM; its last counters are ours.
                net: last.net,
            },
            None => last,
        };
        if !complete && c.seen.is_none() {
            eprintln!(
                "mvmeter-agent: {}: carried from the last run but not found running or \
                 stopped in the same cgroup; the time since the last run stopped is not metered",
                c.sandbox_id
            );
            return None;
        }
        let mut i = self.gap_interval(c, end, at, "agent_restart");
        i.flags.push("missed_stop".into());
        if !complete {
            i.flags.push("stats_lost".into());
        }
        Some(i)
    }

    /// Settle carried sandboxes no adapter reported as running: call it
    /// once the adapters' startup scans have been delivered. Ones still
    /// running stay carried for a late `partial_start` (or the next
    /// checkpoint), so call it again now and then while there are any. A
    /// sandbox whose cgroup is still there but empty stopped while the agent
    /// was down: it gets an interval up to when it was last seen (its stop
    /// time is unknown) with the CPU, IO and network it used until it
    /// stopped, flagged `missed_stop`. If it left a snapshot behind, that is
    /// metered from there on.
    pub fn settle_carried(&mut self) -> Vec<UsageInterval> {
        let mut out = Vec::new();
        let mut ids: Vec<String> = self.carried.keys().cloned().collect();
        ids.sort();
        for id in ids {
            if self.carried[&id].vmm_exited {
                // Only a snapshot: meter the gap, and go on metering it
                // while it is still there.
                let now = crate::now_ms();
                let cgroup = self.carried[&id].cgroup.clone();
                let gap = self.carried_snapshot_gap(&id, now);
                self.keep_snapshot(&id, now, &cgroup, gap.as_ref());
                out.extend(gap);
                continue;
            }
            let c = &self.carried[&id];
            if c.same_cgroup() && cgroup::populated(&c.cgroup).ok() == Some(true) {
                // Still running: an adapter that reports late (e.g. one
                // waiting on orchestrator metadata) will still match it.
                continue;
            }
            let c = self.carried.remove(&id).expect("listed");
            let at = c.seen.map_or(c.at_ms, |s| s.at_ms);
            let (cgroup, identity) = (c.cgroup.clone(), c.identity.clone());
            let gap = self.salvage(c);
            // The VMM is gone but its snapshot may not be.
            if self.measure(&id, Instant::now() + SNAPSHOT_BUDGET) {
                self.open_snapshot_only(&id, at, identity, &cgroup, None);
            } else {
                self.holds.remove(&id);
            }
            out.extend(gap);
        }
        out
    }

    /// Go on metering the snapshot of an exited VMM after the gap `prev`,
    /// if it is still there.
    fn keep_snapshot(&mut self, id: &str, at_ms: u64, cgroup: &Path, prev: Option<&UsageInterval>) {
        let Some(prev) = prev else { return };
        if self.measure(id, Instant::now() + SNAPSHOT_BUDGET) {
            let run = Some(prev.run_start());
            self.open_snapshot_only(id, at_ms, prev.identity.clone(), cgroup, run);
        } else {
            self.holds.remove(id);
        }
    }

    fn gap_interval(&mut self, c: Carried, end: Sample, end_ms: u64, flag: &str) -> UsageInterval {
        let b = Sample::from_counters(&c.counters);
        let (snapshot_bytes, snapshot_object_bytes) =
            c.snapshot.as_ref().map_or((0, 0), Hold::sizes);
        let mut flags = vec![flag.to_string()];
        if c.vmm_exited {
            flags.push("vmm_exited".into());
        } else if alloc_unknown(c.state, c.vcpus, c.mem_bytes) {
            flags.push("alloc_unknown".into());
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
            run_start_ms: c.run_start_ms,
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
        let fresh = ev.kind == LifecycleKind::Start && !ev.partial_start;
        let sidecar = self.sidecar(&ev.sandbox_id, fresh);
        let taps = sidecar.all_taps();
        let netns = sidecar.netns.clone();
        // The counters of a missed run began at zero, or where the runs
        // before it in the same cgroup ended. So did those of a start in a
        // cgroup the adapter saw created.
        let fresh_start = ev.kind == LifecycleKind::Start
            && !ev.partial_start
            && ev.meta.as_ref().is_some_and(|m| m.cgroup_fresh);
        let counted = ev.counted.as_deref().copied().unwrap_or_default();
        let sample = if ev.missed_start || fresh_start {
            Sample::from_counters(&counted)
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
        if alloc_unknown(state, vcpus, mem_bytes) {
            flags.push("alloc_unknown".into());
        }
        let fresh_cgroup =
            ev.kind == LifecycleKind::Start && !ev.partial_start && counted.cpu_usage_usec == 0;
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
                seen_ms: ev.at_ms,
                seen_peak: 0,
                run_start_ms: None,
                cgroup: ev.cgroup_path.clone(),
                cgroup_ino: checkpoint::inode(&ev.cgroup_path),
                identity: if has_meta {
                    meta.identity
                } else {
                    sidecar.identity()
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
        let carry = fresh.then(|| {
            let at = ev.at_ms.max(open.start_ms);
            let run = open.run_start_ms.unwrap_or(open.start_ms);
            self.carried_entry(&ev.sandbox_id, &open, at, &end, Some(run))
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
            run_start_ms: open.run_start_ms,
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
